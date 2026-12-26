// SPDX-License-Identifier: GPL-3.0-or-later
//! Phase 3 (`M16.CLI`) lifecycle commands:
//! - `ucc-cli run` (Steam `%command%` wrapper with profile activation and restore on exit)
//! - `ucc-cli export` / `ucc-cli import` (Linux & Windows 11 portable configuration bundles)
//! - `ucc-cli reset --safe` (revert manual fan curves and switch to canonical safe/balanced profile)

use crate::cli::{ExportArgs, ExportPlatformArg, ImportArgs, ResetArgs, RunArgs};
use crate::client::CliClient;
use crate::format::{err_json, print_json, write_stdout_line};
use crate::outln;
use serde_json::{json, Value};
use std::path::PathBuf;
use ucc_config::{
    downgrade_settings_v1_2_to_v1_0, upgrade_settings_v1_0_to_v1_2, ConfigManager,
    ConfigSchemaVersion, MigrationGuardState, UccSettings, PROFILE_ID_OFFICE,
};

/// Bundle format tag for portable Linux/Windows 11 configuration export & import.
pub const PORTABLE_BUNDLE_FORMAT: &str = "ucc-portable-bundle";

fn current_platform_label() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

fn resolve_target_platform(arg: ExportPlatformArg) -> &'static str {
    match arg {
        ExportPlatformArg::Auto => current_platform_label(),
        ExportPlatformArg::Linux => "linux",
        ExportPlatformArg::Windows => "windows",
    }
}

fn resolve_config_manager(custom_path: Option<&PathBuf>) -> ConfigManager {
    match custom_path {
        Some(path) => ConfigManager::with_custom_path(path.clone()),
        None => ConfigManager::new(),
    }
}

/// Executes `ucc-cli export` without requiring a live D-Bus connection.
pub fn run_export(args: &ExportArgs, json_mode: bool) -> Result<(), i32> {
    let mgr = resolve_config_manager(args.config.as_ref());
    if let Some(custom_path) = args.config.as_ref() {
        if mgr.resolve_read_path().is_none() {
            return Err(err_json(
                &format!("Configuration file not found: {}", custom_path.display()),
                json_mode,
                1,
            ));
        }
    }
    let settings = match mgr.load() {
        Ok(s) => s,
        Err(err) => {
            return Err(err_json(
                &format!("Failed to load configuration for export: {err}"),
                json_mode,
                1,
            ));
        }
    };

    let target_schema = match ConfigSchemaVersion::parse(&args.schema) {
        Ok(v) => v,
        Err(err) => {
            return Err(err_json(&err.to_string(), json_mode, 1));
        }
    };

    let normalized = match target_schema {
        ConfigSchemaVersion::V1_2 => match upgrade_settings_v1_0_to_v1_2(&settings) {
            Ok((upgraded, _)) => upgraded,
            Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
        },
        ConfigSchemaVersion::V1_0 => {
            match downgrade_settings_v1_2_to_v1_0(&settings, &MigrationGuardState::clean(0)) {
                Ok((downgraded, _)) => downgraded,
                Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
            }
        }
    };

    let source_platform = resolve_target_platform(args.platform);
    let settings_val = match serde_json::to_value(&normalized) {
        Ok(v) => v,
        Err(err) => {
            return Err(err_json(
                &format!("Failed to encode settings for export: {err}"),
                json_mode,
                1,
            ));
        }
    };
    let bundle = json!({
        "format": PORTABLE_BUNDLE_FORMAT,
        "schemaVersion": target_schema.as_str(),
        "sourcePlatform": source_platform,
        "settings": settings_val,
    });

    let serialized = match serde_json::to_string_pretty(&bundle) {
        Ok(s) => s,
        Err(err) => {
            return Err(err_json(
                &format!("Failed to serialize export bundle: {err}"),
                json_mode,
                1,
            ));
        }
    };

    if let Some(output_path) = &args.output {
        if let Err(err) =
            ucc_config::write_atomic(output_path, format!("{serialized}\n").as_bytes())
        {
            return Err(err_json(
                &format!(
                    "Failed to write export bundle to '{}': {err}",
                    output_path.display()
                ),
                json_mode,
                1,
            ));
        }
        if json_mode {
            print_json(&json!({
                "ok": true,
                "output": output_path.display().to_string(),
                "schemaVersion": target_schema.as_str(),
                "sourcePlatform": source_platform,
            }))
        } else {
            outln!(
                "Exported {} configuration (schema v{}) to {}",
                source_platform,
                target_schema.as_str(),
                output_path.display()
            )
        }
    } else {
        write_stdout_line(&serialized)
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CliJournalRecordLine {
    schema_version: u16,
    tx_id: u64,
    checksum_fnv64: u64,
    #[serde(default)]
    boot_id: Option<String>,
    entry: ucc_contracts::JournalEntry,
}

const MAX_JOURNAL_SCAN_BYTES: usize = 4 * 1024 * 1024;
const EXPECTED_TX_JOURNAL_SCHEMA_VERSION: u16 = 1;

const fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_boot_id_hex(s: &str) -> Option<[u8; 16]> {
    let raw = s.as_bytes();
    if raw.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for i in 0..16 {
        let hi = decode_hex_nibble(raw[i * 2])?;
        let lo = decode_hex_nibble(raw[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

struct Fnv1a64Writer(u64);

impl Fnv1a64Writer {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

impl std::io::Write for Fnv1a64Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
fn journal_fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hasher = Fnv1a64Writer::new();
    hasher.update(bytes);
    hasher.finish()
}

fn verify_journal_checksum(rec: &CliJournalRecordLine) -> Option<Option<[u8; 16]>> {
    let boot_id_bytes = match rec.boot_id.as_deref() {
        Some(hex) => Some(parse_boot_id_hex(hex)?),
        None => None,
    };
    let mut hasher = Fnv1a64Writer::new();
    hasher.update(&rec.schema_version.to_le_bytes());
    hasher.update(&rec.tx_id.to_le_bytes());
    if let Some(ref bid) = boot_id_bytes {
        hasher.update(bid);
    }
    serde_json::to_writer(&mut hasher, &rec.entry).ok()?;
    if hasher.finish() == rec.checksum_fnv64 {
        Some(boot_id_bytes)
    } else {
        None
    }
}

fn write_state_reachable(
    from: ucc_contracts::WriteState,
    target: ucc_contracts::WriteState,
) -> bool {
    use ucc_contracts::WriteState;
    const ALL: [WriteState; 11] = [
        WriteState::NotStarted,
        WriteState::Dispatched,
        WriteState::ConfirmedApplied,
        WriteState::ConfirmedNotApplied,
        WriteState::OutcomeUnknown,
        WriteState::CompensationPending,
        WriteState::Compensated,
        WriteState::CompensationUnknown,
        WriteState::CompensationFailed,
        WriteState::CompensationConflict,
        WriteState::Superseded,
    ];
    let mut visited = [false; 11];
    if let Some(start_idx) = ALL.iter().position(|&s| s == from) {
        visited[start_idx] = true;
    }
    let mut stack = [WriteState::NotStarted; 11];
    let mut top = 1usize;
    stack[0] = from;
    while top > 0 {
        top -= 1;
        let cur = stack[top];
        for (idx, &cand) in ALL.iter().enumerate() {
            if cur.can_transition_to(cand) {
                if cand == target {
                    return true;
                }
                if !visited[idx] {
                    visited[idx] = true;
                    stack[top] = cand;
                    top += 1;
                }
            }
        }
    }
    false
}

#[cfg(unix)]
const fn unix_read_nofollow_flags() -> i32 {
    libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC
}

#[allow(clippy::disallowed_methods)] // Audited O_NOFOLLOW / FILE_FLAG_OPEN_REPARSE_POINT read wrapper.
fn read_file_bounded(path: &std::path::Path, max_bytes: usize) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).custom_flags(unix_read_nofollow_flags());
            opts.open(path)?
        }
        #[cfg(windows)]
        {
            let abs_path = std::path::absolute(path)?;
            if let Some(parent) = abs_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                ucc_config::verify_ancestors_no_reparse(parent).map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string())
                })?;
            }
            use std::os::windows::fs::OpenOptionsExt;
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true)
                .custom_flags(ucc_config::FILE_FLAG_OPEN_REPARSE_POINT);
            #[allow(clippy::disallowed_methods)]
            // ancestor-checked + FILE_FLAG_OPEN_REPARSE_POINT read
            opts.open(&abs_path)?
        }
        #[cfg(not(any(unix, windows)))]
        {
            std::fs::File::open(path)?
        }
    };
    let meta = file.metadata()?;
    #[cfg(windows)]
    {
        if ucc_config::is_reparse_point_or_symlink(&meta) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "refusing to read symlink/reparse point '{}'",
                    path.display()
                ),
            ));
        }
    }
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing to read non-regular file '{}'", path.display()),
        ));
    }
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}

#[derive(Debug, PartialEq, Eq)]
enum JournalCheckOutcome {
    Clean,
    Torn(String),
    Unreadable(String),
}

const MAX_SYMLINK_RESOLVE_DEPTH: usize = 32;

fn normalize_abs_path(path: &std::path::Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    normalize_abs_path_inner(&abs, 0)
}

fn normalize_abs_path_inner(abs: &std::path::Path, depth: usize) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(abs) {
        return canon;
    }
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            std::path::Component::RootDir => out.push(comp.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                }
                if let Ok(canon) = std::fs::canonicalize(&out) {
                    out = canon;
                }
            }
            std::path::Component::Normal(seg) => {
                out.push(seg);
                if let Ok(canon) = std::fs::canonicalize(&out) {
                    out = canon;
                } else if depth < MAX_SYMLINK_RESOLVE_DEPTH {
                    if let Ok(target) = std::fs::read_link(&out) {
                        let resolved_target = if target.is_absolute() {
                            target
                        } else if let Some(parent) = out.parent() {
                            parent.join(target)
                        } else {
                            target
                        };
                        out = normalize_abs_path_inner(&resolved_target, depth + 1);
                    }
                }
            }
        }
    }
    if let Ok(canon) = std::fs::canonicalize(&out) {
        return canon;
    }
    out
}

fn is_live_system_config_target(custom_config: Option<&PathBuf>) -> bool {
    let target = custom_config
        .cloned()
        .unwrap_or_else(|| ConfigManager::new().resolve_write_path());
    let norm_target = normalize_abs_path(&target);
    #[cfg(not(any(unix, windows)))]
    let _ = &norm_target;
    #[cfg(unix)]
    {
        let etc_ucc = normalize_abs_path(std::path::Path::new("/etc/ucc"));
        let var_ucc = normalize_abs_path(std::path::Path::new("/var/lib/ucc"));
        if norm_target.starts_with(&etc_ucc) || norm_target.starts_with(&var_ucc) {
            return true;
        }
    }
    #[cfg(windows)]
    {
        let norm_win = |p: &std::path::Path| -> String {
            let s = p.to_string_lossy();
            let stripped = s
                .strip_prefix(r"\\?\UNC\")
                .map(|rest| format!(r"\\{rest}"))
                .or_else(|| s.strip_prefix(r"\\?\").map(str::to_string))
                .unwrap_or_else(|| s.into_owned());
            stripped.replace('/', r"\").to_ascii_lowercase()
        };
        let target_s = norm_win(&norm_target);
        let norm_sys = normalize_abs_path(&ucc_config::default_system_settings_path());
        let sys_s = norm_win(&norm_sys);
        if target_s == sys_s {
            return true;
        }
        if let Some(dir) = norm_sys.parent() {
            let mut dir_s = norm_win(dir);
            if !dir_s.ends_with('\\') {
                dir_s.push('\\');
            }
            if target_s.starts_with(&dir_s) || target_s == dir_s.trim_end_matches('\\') {
                return true;
            }
        }
    }
    false
}

fn inspect_journal_paths(candidates: &[PathBuf]) -> JournalCheckOutcome {
    for path in candidates {
        let bytes = match read_file_bounded(path, MAX_JOURNAL_SCAN_BYTES) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return JournalCheckOutcome::Torn(format!(
                    "'{}' exceeds maximum journal size",
                    path.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return JournalCheckOutcome::Unreadable(format!(
                    "cannot inspect '{}': {err}",
                    path.display()
                ));
            }
        };
        let Ok(raw) = String::from_utf8(bytes) else {
            return JournalCheckOutcome::Torn(format!("'{}' is not valid UTF-8", path.display()));
        };
        if raw.trim().is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
            if let Some(st) = val.get("state").and_then(Value::as_str) {
                let committed =
                    st.eq_ignore_ascii_case("committed") || st.eq_ignore_ascii_case("rolled_back");
                if !committed {
                    return JournalCheckOutcome::Torn(format!(
                        "'{}' has unresolved state '{st}'",
                        path.display()
                    ));
                }
                continue;
            }
        }
        // Append-only TxJournal JSONL records must terminate with '\n'; an unterminated
        // final line indicates a torn tail.
        if !raw.ends_with('\n') {
            return JournalCheckOutcome::Torn(format!(
                "'{}' has an unterminated trailing record",
                path.display()
            ));
        }
        let mut by_tx: std::collections::BTreeMap<
            u64,
            std::collections::BTreeMap<u64, (ucc_contracts::JournalEntry, bool)>,
        > = std::collections::BTreeMap::new();
        let mut tx_boot_ids: std::collections::BTreeMap<u64, Option<[u8; 16]>> =
            std::collections::BTreeMap::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(rec) = serde_json::from_str::<CliJournalRecordLine>(trimmed) else {
                return JournalCheckOutcome::Torn(format!(
                    "'{}' contains a malformed JSONL record",
                    path.display()
                ));
            };
            let verified_boot_id = if rec.schema_version == EXPECTED_TX_JOURNAL_SCHEMA_VERSION {
                verify_journal_checksum(&rec)
            } else {
                None
            };
            let Some(boot_id_bytes) = verified_boot_id else {
                return JournalCheckOutcome::Torn(format!(
                    "'{}' has unsupported schema_version or checksum mismatch",
                    path.display()
                ));
            };
            if let Some(prev_bid) = tx_boot_ids.insert(rec.tx_id, boot_id_bytes) {
                if prev_bid != boot_id_bytes {
                    return JournalCheckOutcome::Torn(format!(
                        "'{}' has inconsistent boot_id for tx {}",
                        path.display(),
                        rec.tx_id
                    ));
                }
            }
            let ops = by_tx.entry(rec.tx_id).or_default();
            let prev_mutated = if let Some((prev_entry, prev_m)) = ops.get(&rec.entry.op_id.0) {
                if prev_entry.resource != rec.entry.resource
                    || prev_entry.expected_resource_rev != rec.entry.expected_resource_rev
                {
                    return JournalCheckOutcome::Torn(format!(
                        "'{}' changed immutable op identity for tx {} op {}",
                        path.display(),
                        rec.tx_id,
                        rec.entry.op_id.0
                    ));
                }
                if prev_entry.state != rec.entry.state
                    && !write_state_reachable(prev_entry.state, rec.entry.state)
                {
                    return JournalCheckOutcome::Torn(format!(
                        "'{}' has invalid WriteState transition {:?} -> {:?} for tx {} op {}",
                        path.display(),
                        prev_entry.state,
                        rec.entry.state,
                        rec.tx_id,
                        rec.entry.op_id.0
                    ));
                }
                *prev_m
            } else {
                false
            };
            let had_hw_mutation = prev_mutated
                || matches!(
                    rec.entry.state,
                    ucc_contracts::WriteState::Dispatched
                        | ucc_contracts::WriteState::ConfirmedApplied
                        | ucc_contracts::WriteState::OutcomeUnknown
                );
            ops.insert(rec.entry.op_id.0, (rec.entry, had_hw_mutation));
        }
        let mut unresolved_resources: std::collections::BTreeMap<
            u64,
            std::collections::BTreeSet<String>,
        > = std::collections::BTreeMap::new();
        for (tx_id, latest_ops) in by_tx {
            let mut has_uncompensated_superseded = false;
            let latest_entries: Vec<ucc_contracts::JournalEntry> = latest_ops
                .into_values()
                .map(|(mut entry, mutated)| {
                    if entry.state == ucc_contracts::WriteState::Superseded {
                        if mutated {
                            has_uncompensated_superseded = true;
                        } else {
                            entry.state = ucc_contracts::WriteState::ConfirmedNotApplied;
                        }
                    }
                    entry
                })
                .collect();
            let outcome = ucc_contracts::compute_tx_outcome(&latest_entries);
            if has_uncompensated_superseded
                || matches!(
                    outcome,
                    ucc_contracts::TxOutcome::Unknown | ucc_contracts::TxOutcome::PartiallyApplied
                )
            {
                let res_set: std::collections::BTreeSet<String> = latest_entries
                    .iter()
                    .filter(|e| {
                        e.resource.0 != "__tx_persisted__"
                            && !matches!(
                                e.state,
                                ucc_contracts::WriteState::NotStarted
                                    | ucc_contracts::WriteState::ConfirmedNotApplied
                                    | ucc_contracts::WriteState::Compensated
                            )
                    })
                    .map(|e| e.resource.0.clone())
                    .collect();
                unresolved_resources.insert(tx_id, res_set);
            } else if matches!(outcome, ucc_contracts::TxOutcome::Committed) {
                let covered: std::collections::BTreeSet<&str> = latest_entries
                    .iter()
                    .filter(|e| {
                        e.state == ucc_contracts::WriteState::ConfirmedApplied
                            && e.resource.0 != "__tx_persisted__"
                    })
                    .map(|e| e.resource.0.as_str())
                    .collect();
                unresolved_resources.retain(|_, res_set| {
                    if res_set.is_empty() {
                        return true;
                    }
                    res_set.retain(|r| !covered.contains(r.as_str()));
                    !res_set.is_empty()
                });
            }
        }
        if !unresolved_resources.is_empty() {
            return JournalCheckOutcome::Torn(format!(
                "'{}' contains an unresolved transaction",
                path.display()
            ));
        }
    }
    JournalCheckOutcome::Clean
}

fn check_scoped_journal(custom_config: Option<&PathBuf>, live_target: bool) -> JournalCheckOutcome {
    let mut candidates = Vec::new();
    let cfg_path = custom_config
        .cloned()
        .unwrap_or_else(|| ConfigManager::new().resolve_write_path());
    let cfg_path = normalize_abs_path(&cfg_path);
    if let Some(parent) = cfg_path.parent() {
        candidates.push(parent.join("tx_journal.json"));
    }
    // #49: Only inspect system-wide daemon journals when downgrading the live system config;
    // offline portable imports to an independent `--config` path must not fail on root-only `/run/ucc`.
    if live_target {
        #[cfg(unix)]
        let sys_paths = [
            PathBuf::from("/var/lib/ucc/tx_journal.json"),
            PathBuf::from("/run/ucc/tx_journal.json"),
        ];
        #[cfg(windows)]
        let sys_paths = {
            let sys_dir = ucc_config::default_system_settings_path()
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData\ucc-rusted"));
            [
                sys_dir.join("tx_journal.json"),
                sys_dir.join("run").join("tx_journal.json"),
            ]
        };
        #[cfg(not(any(unix, windows)))]
        let sys_paths: [PathBuf; 0] = [];
        for sys_path in sys_paths {
            if !candidates.contains(&sys_path) {
                candidates.push(sys_path);
            }
        }
    }
    inspect_journal_paths(&candidates)
}

fn resolve_downgrade_guard(
    custom_config: Option<&PathBuf>,
    parsed_bundle: &Value,
    imported_settings: &UccSettings,
) -> Result<MigrationGuardState, ucc_config::ConfigMigrationError> {
    let live_target = is_live_system_config_target(custom_config);
    match check_scoped_journal(custom_config, live_target) {
        JournalCheckOutcome::Clean => {}
        JournalCheckOutcome::Torn(_) => {
            return Err(ucc_config::ConfigMigrationError::DowngradeBlockedTornJournal);
        }
        JournalCheckOutcome::Unreadable(reason) => {
            return Err(
                ucc_config::ConfigMigrationError::DowngradeBlockedUnreadableJournal(reason),
            );
        }
    }

    let cfg_path = custom_config
        .cloned()
        .unwrap_or_else(|| ConfigManager::new().resolve_write_path());
    let cfg_path = normalize_abs_path(&cfg_path);
    let mut floor_candidates = Vec::new();
    if let Some(parent) = cfg_path.parent() {
        floor_candidates.push(parent.join(ucc_config::REVOCATION_FLOOR_FILENAME));
    }
    if live_target {
        #[cfg(unix)]
        let sys_floor =
            Some(PathBuf::from("/var/lib/ucc").join(ucc_config::REVOCATION_FLOOR_FILENAME));
        #[cfg(windows)]
        let sys_floor = Some(
            ucc_config::default_system_settings_path()
                .parent()
                .map(|d| d.join(ucc_config::REVOCATION_FLOOR_FILENAME))
                .unwrap_or_else(|| {
                    PathBuf::from(r"C:\ProgramData\ucc-rusted")
                        .join(ucc_config::REVOCATION_FLOOR_FILENAME)
                }),
        );
        #[cfg(not(any(unix, windows)))]
        let sys_floor: Option<PathBuf> = None;
        if let Some(sys_floor) = sys_floor {
            if !floor_candidates.contains(&sys_floor) {
                floor_candidates.push(sys_floor);
            }
        }
    }

    let mut durable_floor: Option<u64> = None;
    for candidate in &floor_candidates {
        if let Some(floor) = ucc_config::read_durable_revocation_floor(candidate)? {
            durable_floor = Some(durable_floor.map_or(floor, |cur| cur.max(floor)));
        }
    }

    // #54: Live in-place downgrade MUST establish the authoritative durable revocation floor;
    // fail closed if no persisted trust-floor evidence is available for a live target.
    let effective_durable_floor = match durable_floor {
        Some(floor) => floor,
        None if live_target => {
            return Err(
                ucc_config::ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(
                    "no durable revocation_floor.json found for live system configuration"
                        .to_string(),
                ),
            );
        }
        None => 0,
    };

    let parse_opt_u64_field = |key: &str| -> Result<Option<u64>, ucc_config::ConfigMigrationError> {
        match parsed_bundle.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                ucc_config::ConfigMigrationError::DowngradeBlockedUnavailableTrustFloor(format!(
                    "invalid non-integer or negative '{key}' field in import bundle"
                ))
            }),
        }
    };
    let target_floor = match parse_opt_u64_field("targetRevocationFloor")? {
        Some(n) => n,
        None => match parse_opt_u64_field(ucc_config::REVOCATION_FLOOR_KEY)? {
            Some(n) => n,
            None => ucc_config::extract_settings_revocation_floor(imported_settings).unwrap_or(0),
        },
    };

    Ok(MigrationGuardState {
        has_torn_journal: false,
        durable_revocation_floor: effective_durable_floor,
        target_revocation_floor: target_floor,
    })
}

/// Executes `ucc-cli import` without requiring a live D-Bus connection.
pub fn run_import(args: &ImportArgs, json_mode: bool) -> Result<(), i32> {
    if !args.dry_run {
        crate::client::ensure_writable(json_mode)?;
    }
    let raw = match read_file_bounded(&args.input, ucc_config::MAX_CONFIG_FILE_BYTES) {
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(err) => {
                return Err(err_json(
                    &format!(
                        "Import file '{}' is not valid UTF-8: {err}",
                        args.input.display()
                    ),
                    json_mode,
                    1,
                ));
            }
        },
        Ok(None) => {
            return Err(err_json(
                &format!(
                    "Import file '{}' exceeds maximum allowed size of {} bytes",
                    args.input.display(),
                    ucc_config::MAX_CONFIG_FILE_BYTES
                ),
                json_mode,
                1,
            ));
        }
        Err(err) => {
            return Err(err_json(
                &format!(
                    "Failed to read import file '{}': {err}",
                    args.input.display()
                ),
                json_mode,
                1,
            ));
        }
    };

    let parsed_val: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return Err(err_json(
                &format!("Invalid JSON in import file: {err}"),
                json_mode,
                1,
            ));
        }
    };

    let (source_platform, imported_settings) = match parsed_val.get("format") {
        Some(Value::String(fmt)) if fmt == PORTABLE_BUNDLE_FORMAT => {
            match parsed_val.get("schemaVersion") {
                None | Some(Value::Null) => {}
                Some(Value::String(schema_str)) => {
                    if let Err(err) = ConfigSchemaVersion::parse(schema_str) {
                        return Err(err_json(&err.to_string(), json_mode, 1));
                    }
                }
                Some(other) => {
                    return Err(err_json(
                        &format!("Unsupported configuration schema version '{other}'"),
                        json_mode,
                        1,
                    ));
                }
            }
            let platform = parsed_val
                .get("sourcePlatform")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let Some(settings_val) = parsed_val.get("settings").cloned() else {
                return Err(err_json(
                    "Portable configuration bundle is missing required 'settings' object",
                    json_mode,
                    1,
                ));
            };
            let settings: UccSettings = match serde_json::from_value(settings_val) {
                Ok(s) => s,
                Err(err) => {
                    return Err(err_json(
                        &format!("Invalid settings inside portable bundle: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };
            (platform, settings)
        }
        Some(other) => {
            return Err(err_json(
                &format!("Unsupported bundle format {other} (expected '{PORTABLE_BUNDLE_FORMAT}')"),
                json_mode,
                1,
            ));
        }
        None => {
            let settings: UccSettings = match serde_json::from_value(parsed_val.clone()) {
                Ok(s) => s,
                Err(err) => {
                    return Err(err_json(
                        &format!("Invalid UCC settings JSON: {err}"),
                        json_mode,
                        1,
                    ));
                }
            };
            ("raw".to_string(), settings)
        }
    };

    let final_settings = if args.downgrade_to_v1_0 {
        let guard =
            match resolve_downgrade_guard(args.config.as_ref(), &parsed_val, &imported_settings) {
                Ok(g) => g,
                Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
            };
        match downgrade_settings_v1_2_to_v1_0(&imported_settings, &guard) {
            Ok((s, _)) => s,
            Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
        }
    } else {
        match upgrade_settings_v1_0_to_v1_2(&imported_settings) {
            Ok((s, _)) => s,
            Err(err) => return Err(err_json(&err.to_string(), json_mode, 1)),
        }
    };

    if let Err(err) = ConfigManager::validate_settings(&final_settings) {
        return Err(err_json(
            &format!("Imported configuration failed validation: {err}"),
            json_mode,
            1,
        ));
    }

    let target_schema = if args.downgrade_to_v1_0 { "1.0" } else { "1.2" };

    if !args.dry_run {
        let mgr = resolve_config_manager(args.config.as_ref());
        if let Err(err) = mgr.save(&final_settings) {
            return Err(err_json(
                &format!("Failed to save imported configuration: {err}"),
                json_mode,
                1,
            ));
        }
    }

    if json_mode {
        print_json(&json!({
            "ok": true,
            "dryRun": args.dry_run,
            "sourcePlatform": source_platform,
            "targetPlatform": current_platform_label(),
            "schemaVersion": target_schema,
        }))
    } else if args.dry_run {
        outln!(
            "Validated {} bundle for {} (schema v{}, dry-run: no changes written)",
            source_platform,
            current_platform_label(),
            target_schema
        )
    } else {
        outln!(
            "Imported {} configuration into {} (schema v{})",
            source_platform,
            current_platform_label(),
            target_schema
        )
    }
}

/// Executes `ucc-cli run` (Steam `%command%` launcher wrapper).
///
/// When `--profile <ID>` is provided, activates that profile before launching the child command
/// and restores the previously active profile when the child exits, propagating its exit code.
pub async fn run_wrapped_command(args: &RunArgs, json_mode: bool) -> i32 {
    run_wrapped_command_with_connector(args, json_mode, || CliClient::connect_with_json(json_mode))
        .await
}

/// Variant of [`run_wrapped_command`] that connects to an explicit D-Bus address and service name
/// without reading process environment variables.
#[cfg(unix)]
pub async fn run_wrapped_command_with_bus_and_service(
    args: &RunArgs,
    bus_address: &str,
    service_name: &str,
    json_mode: bool,
) -> i32 {
    let bus_address = bus_address.to_string();
    let service_name = service_name.to_string();
    run_wrapped_command_with_connector(args, json_mode, move || async move {
        CliClient::connect_with_bus_and_service(&bus_address, &service_name, json_mode).await
    })
    .await
}

async fn run_wrapped_command_with_connector<F, Fut>(
    args: &RunArgs,
    json_mode: bool,
    connect: F,
) -> i32
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<CliClient, i32>>,
{
    if args.command.is_empty() {
        return err_json(
            "No command provided to 'ucc-cli run' (usage: ucc-cli run [--profile <ID>] -- <CMD> [ARGS...])",
            json_mode,
            1,
        );
    }

    #[cfg(unix)]
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();

    let mut active_client: Option<(CliClient, crate::client::TempProfileLeaseHandle, String)> =
        None;

    if let Some(target_profile) = args.profile.as_deref() {
        if target_profile.trim().is_empty() {
            return err_json(
                "Profile ID cannot be empty for temporary profile activation",
                json_mode,
                1,
            );
        }
        let client = match connect().await {
            Ok(c) => c,
            Err(code) => return code,
        };
        let lease_handle = match client
            .acquire_temp_profile_lease(target_profile, None, json_mode)
            .await
        {
            Ok(h) => h,
            Err(code) => return code,
        };
        active_client = Some((client, lease_handle, target_profile.to_string()));
    }

    #[cfg(unix)]
    {
        let pending_sig_code = tokio::select! {
            biased;
            _ = async {
                if let Some(ref mut s) = sigint {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => Some(130),
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => Some(143),
            _ = async {
                if let Some(ref mut s) = sighup {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => Some(129),
            _ = std::future::ready(()) => None,
        };
        if let Some(sig_code) = pending_sig_code {
            if let Some((client, lease_handle, profile_id)) = active_client.as_ref() {
                if let Err((_, msg)) = client
                    .release_temp_profile_lease(lease_handle, profile_id)
                    .await
                {
                    crate::format::write_stderr_line(&format!("Warning: {msg}"));
                }
            }
            return sig_code;
        }
    }

    let mut child = match tokio::process::Command::new(&args.command[0])
        .args(&args.command[1..])
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            if let Some((client, lease_handle, profile_id)) = active_client.as_ref() {
                if let Err((_, msg)) = client
                    .release_temp_profile_lease(lease_handle, profile_id)
                    .await
                {
                    crate::format::write_stderr_line(&format!("Warning: {msg}"));
                }
            }
            let spawn_exit_code = if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            return err_json(
                &format!("Failed to spawn '{}': {err}", args.command[0]),
                json_mode,
                spawn_exit_code,
            );
        }
    };

    // `#![forbid(unsafe_code)]` prevents calling `libc::kill` directly, so we spawn
    // the system `kill` binary for graceful signal forwarding and log a warning before
    // falling back to `child.start_kill()` (SIGKILL) if spawning `kill` fails or exits non-zero.
    #[cfg(unix)]
    enum ForwardOutcome {
        Sent,
        Exited(std::process::ExitStatus),
        Failed,
    }

    #[cfg(unix)]
    async fn forward_signal(child: &mut tokio::process::Child, sig_name: &str) -> ForwardOutcome {
        if let Some(pid) = child.id() {
            const KILL_CANDIDATES: &[&str] = &[
                "/bin/kill",
                "/usr/bin/kill",
                "/run/current-system/sw/bin/kill",
            ];
            let pid_str = pid.to_string();
            for &kill_bin in KILL_CANDIDATES {
                match tokio::process::Command::new(kill_bin)
                    .args(["-s", sig_name, &pid_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .await
                {
                    Ok(status) => {
                        return if status.success() {
                            ForwardOutcome::Sent
                        } else if let Ok(Some(exit)) = child.try_wait() {
                            ForwardOutcome::Exited(exit)
                        } else {
                            crate::format::write_stderr_line(&format!(
                                "Warning: '{kill_bin}' exited with status {status} while forwarding SIG{sig_name} to child PID {pid}; falling back to SIGKILL via start_kill()"
                            ));
                            ForwardOutcome::Failed
                        };
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        crate::format::write_stderr_line(&format!(
                            "Warning: failed to spawn '{kill_bin}' to forward SIG{sig_name} to child PID {pid} ({err}); falling back to SIGKILL via start_kill()"
                        ));
                        return ForwardOutcome::Failed;
                    }
                }
            }
            crate::format::write_stderr_line(&format!(
                "Warning: neither /bin/kill, /usr/bin/kill, nor /run/current-system/sw/bin/kill found to forward SIG{sig_name} to child PID {pid}; falling back to SIGKILL via start_kill()"
            ));
            ForwardOutcome::Failed
        } else if let Ok(Some(exit)) = child.try_wait() {
            ForwardOutcome::Exited(exit)
        } else {
            ForwardOutcome::Failed
        }
    }

    #[cfg(unix)]
    let (status, interrupted_code) = {
        let mut interrupted_code: Option<i32> = None;
        let mut grace_deadline: Option<tokio::time::Instant> = None;
        let mut keepalive = tokio::time::interval(CliClient::SESSION_LEASE_KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so the first keepalive fires after 120s.
        keepalive.tick().await;
        let mut keepalive_active = active_client.is_some();
        let mut keepalive_fut: Option<super::KeepaliveFuture<'_>> = None;
        let res = loop {
            tokio::select! {
                res = child.wait() => break res,
                res = async { if let Some(fut) = keepalive_fut.as_mut() { fut.await } else { std::future::pending().await } }, if keepalive_fut.is_some() => {
                    keepalive_fut = None;
                    if let Err(err) = res {
                        keepalive_active = false;
                        if let Some((_, _, profile_id)) = active_client.as_ref() {
                            crate::format::write_stderr_line(&format!(
                                "Warning: temporary profile lease for '{profile_id}' may have been revoked early (daemon connection lost during keepalive: {err})"
                            ));
                        }
                    }
                }
                _ = keepalive.tick(), if keepalive_active && keepalive_fut.is_none() => {
                    if let Some((client, _, _)) = active_client.as_ref() {
                        keepalive_fut = Some(Box::pin(client.keepalive_session_lease()));
                    } else {
                        keepalive_active = false;
                    }
                }
                _ = async {
                    if let Some(dl) = grace_deadline {
                        tokio::time::sleep_until(dl).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    let _ = child.start_kill();
                    break match tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        child.wait(),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "timed out waiting for killed child process",
                        )),
                    };
                }
                _ = async {
                    if let Some(ref mut s) = sigint {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if interrupted_code.is_some() {
                        let _ = child.start_kill();
                        break match tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            child.wait(),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(_) => Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "timed out waiting for killed child process",
                            )),
                        };
                    }
                    match forward_signal(&mut child, "INT").await {
                        ForwardOutcome::Sent => {
                            interrupted_code = Some(130);
                            grace_deadline = Some(
                                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                            );
                        }
                        ForwardOutcome::Exited(exit) => break Ok(exit),
                        ForwardOutcome::Failed => {
                            interrupted_code = Some(130);
                            let _ = child.start_kill();
                            break match tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                child.wait(),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "timed out waiting for killed child process",
                                )),
                            };
                        }
                    }
                }
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if interrupted_code.is_some() {
                        let _ = child.start_kill();
                        break match tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            child.wait(),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(_) => Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "timed out waiting for killed child process",
                            )),
                        };
                    }
                    match forward_signal(&mut child, "TERM").await {
                        ForwardOutcome::Sent => {
                            interrupted_code = Some(143);
                            grace_deadline = Some(
                                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                            );
                        }
                        ForwardOutcome::Exited(exit) => break Ok(exit),
                        ForwardOutcome::Failed => {
                            interrupted_code = Some(143);
                            let _ = child.start_kill();
                            break match tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                child.wait(),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "timed out waiting for killed child process",
                                )),
                            };
                        }
                    }
                }
                _ = async {
                    if let Some(ref mut s) = sighup {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if interrupted_code.is_some() {
                        let _ = child.start_kill();
                        break match tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            child.wait(),
                        )
                        .await
                        {
                            Ok(r) => r,
                            Err(_) => Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "timed out waiting for killed child process",
                            )),
                        };
                    }
                    match forward_signal(&mut child, "HUP").await {
                        ForwardOutcome::Sent => {
                            interrupted_code = Some(129);
                            grace_deadline = Some(
                                tokio::time::Instant::now() + std::time::Duration::from_secs(5),
                            );
                        }
                        ForwardOutcome::Exited(exit) => break Ok(exit),
                        ForwardOutcome::Failed => {
                            interrupted_code = Some(129);
                            let _ = child.start_kill();
                            break match tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                child.wait(),
                            )
                            .await
                            {
                                Ok(r) => r,
                                Err(_) => Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "timed out waiting for killed child process",
                                )),
                            };
                        }
                    }
                }
            }
        };
        (res, interrupted_code)
    };
    #[cfg(not(unix))]
    let (status, interrupted_code) = {
        let (ctrl_c_tx, mut ctrl_c_rx) = tokio::sync::oneshot::channel::<()>();
        let ctrl_c_task = tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                let _ = ctrl_c_tx.send(());
            } else {
                std::future::pending::<()>().await;
            }
        });
        let mut keepalive = tokio::time::interval(CliClient::SESSION_LEASE_KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so the first keepalive fires after 120s.
        keepalive.tick().await;
        let mut keepalive_active = active_client.is_some();
        let mut keepalive_fut: Option<super::KeepaliveFuture<'_>> = None;
        let mut ctrl_c_dropped = false;
        let result = loop {
            tokio::select! {
                biased;
                res = &mut ctrl_c_rx, if !ctrl_c_dropped => {
                    match res {
                        Ok(()) => {
                            let _ = child.start_kill();
                            let wait_res = tokio::time::timeout(
                                std::time::Duration::from_secs(5),
                                child.wait(),
                            )
                            .await
                            .unwrap_or_else(|_| {
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::TimedOut,
                                    "timed out waiting for child process after Ctrl-C",
                                ))
                            });
                            break (wait_res, Some(130));
                        }
                        Err(_) => {
                            ctrl_c_dropped = true;
                        }
                    }
                }
                res = child.wait() => break (res, None),
                res = async { if let Some(fut) = keepalive_fut.as_mut() { fut.await } else { std::future::pending().await } }, if keepalive_fut.is_some() => {
                    keepalive_fut = None;
                    if let Err(err) = res {
                        keepalive_active = false;
                        if let Some((_, _, profile_id)) = active_client.as_ref() {
                            crate::format::write_stderr_line(&format!(
                                "Warning: temporary profile lease for '{profile_id}' may have been revoked early (daemon connection lost during keepalive: {err})"
                            ));
                        }
                    }
                }
                _ = keepalive.tick(), if keepalive_active && keepalive_fut.is_none() => {
                    if let Some((client, _, _)) = active_client.as_ref() {
                        keepalive_fut = Some(Box::pin(client.keepalive_session_lease()));
                    } else {
                        keepalive_active = false;
                    }
                }
            }
        };
        ctrl_c_task.abort();
        result
    };

    let mut restore_failure: Option<(i32, String)> = None;
    if let Some((client, lease_handle, profile_id)) = active_client.as_ref() {
        if let Err(err) = client
            .release_temp_profile_lease(lease_handle, profile_id)
            .await
        {
            restore_failure = Some(err);
        }
    }

    if let Some(sig_code) = interrupted_code {
        if let Err(err) = status {
            crate::format::write_stderr_line(&format!(
                "Warning: Failed waiting on '{}': {err}",
                args.command[0]
            ));
        }
        if let Some((_, msg)) = restore_failure {
            crate::format::write_stderr_line(&format!("Warning: {msg}"));
        }
        return sig_code;
    }

    let child_code = match status {
        Ok(exit) => exit_status_code(exit),
        Err(err) => err_json(
            &format!("Failed waiting on '{}': {err}", args.command[0]),
            json_mode,
            1,
        ),
    };
    if let Some((restore_code, msg)) = restore_failure {
        if child_code == 0 {
            return err_json(&msg, json_mode, restore_code);
        }
        crate::format::write_stderr_line(&format!("Warning: {msg}"));
    }
    child_code
}

/// Executes `ucc-cli reset --safe`: reverts manual fan overrides and restores the canonical
/// safe/balanced profile (`__ucc_default_office__`).
pub async fn run_reset(client: &CliClient, args: &ResetArgs, json_mode: bool) -> Result<(), i32> {
    if !args.safe {
        return Err(err_json(
            "Pass --safe to confirm reverting manual fan overrides and restoring the balanced safe profile",
            json_mode,
            1,
        ));
    }

    client.ensure_writable(json_mode)?;

    client
        .run_write_rpc_quiet(client.proxy().revert_fan_profiles(), json_mode)
        .await?;

    match crate::client::with_write_rpc_timeout(
        client.proxy().set_active_profile(PROFILE_ID_OFFICE),
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            return Err(err_json(
                &format!(
                    "Manual fan overrides were reverted, but daemon rejected activating safe profile '{PROFILE_ID_OFFICE}'"
                ),
                json_mode,
                1,
            ));
        }
        Err(err) => {
            return Err(crate::client::emit_rpc_error(
                &err,
                &format!(
                    "Manual fan overrides were reverted, but activating safe profile '{PROFILE_ID_OFFICE}' failed"
                ),
                json_mode,
            ));
        }
    }

    if json_mode {
        print_json(&json!({
            "ok": true,
            "mode": "safe",
            "fanProfilesReverted": true,
            "activeProfileId": PROFILE_ID_OFFICE,
        }))
    } else {
        outln!(
            "Safe reset complete: manual fan overrides reverted and profile '{}' activated.",
            PROFILE_ID_OFFICE
        )
    }
}

#[cfg(unix)]
fn exit_status_code(exit: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    exit.code()
        .unwrap_or_else(|| exit.signal().map_or(1, |sig| 128 + sig))
}

#[cfg(not(unix))]
fn exit_status_code(exit: std::process::ExitStatus) -> i32 {
    exit.code().unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_live_system_config_target_classification() {
        #[cfg(unix)]
        {
            assert!(is_live_system_config_target(Some(&PathBuf::from(
                "/etc/ucc/settings.json"
            ))));
            assert!(is_live_system_config_target(Some(&PathBuf::from(
                "/var/lib/ucc/settings.json"
            ))));
            assert!(!is_live_system_config_target(Some(&PathBuf::from(
                "/etc/ucc-other/settings.json"
            ))));
            assert!(!is_live_system_config_target(Some(&PathBuf::from(
                "/tmp/ucc-user-settings.json"
            ))));
        }
        #[cfg(windows)]
        {
            let sys_path = ucc_config::default_system_settings_path();
            assert!(is_live_system_config_target(Some(&sys_path)));
            assert!(!is_live_system_config_target(Some(&PathBuf::from(
                r"C:\Users\test\AppData\Local\ucc\settings.json"
            ))));
        }

        // `None` must classify identically to passing `ConfigManager::new().resolve_write_path()`.
        let resolved = ConfigManager::new().resolve_write_path();
        assert_eq!(
            is_live_system_config_target(None),
            is_live_system_config_target(Some(&resolved))
        );
    }

    #[test]
    fn test_journal_checksum_with_and_without_boot_id() {
        let entry = ucc_contracts::JournalEntry {
            op_id: ucc_contracts::OpId(1),
            resource: ucc_contracts::ResourceKey::new("fan:0"),
            expected_resource_rev: 0,
            baseline_value: ucc_contracts::ResourceValue::U64(0),
            target_value: ucc_contracts::ResourceValue::U64(50),
            state: ucc_contracts::WriteState::ConfirmedApplied,
        };
        let entry_json = serde_json::to_vec(&entry).unwrap();
        let entry_str = std::str::from_utf8(&entry_json).unwrap();
        let schema_version: u16 = EXPECTED_TX_JOURNAL_SCHEMA_VERSION;
        let tx_id: u64 = 42;

        // Legacy record without boot_id.
        let mut legacy_payload = Vec::new();
        legacy_payload.extend_from_slice(&schema_version.to_le_bytes());
        legacy_payload.extend_from_slice(&tx_id.to_le_bytes());
        legacy_payload.extend_from_slice(&entry_json);
        let legacy_csum = journal_fnv1a_64(&legacy_payload);
        let legacy_line = format!(
            "{{\"schema_version\":{schema_version},\"tx_id\":{tx_id},\"checksum_fnv64\":{legacy_csum},\"entry\":{entry_str}}}"
        );
        let legacy_rec: CliJournalRecordLine = serde_json::from_str(&legacy_line).unwrap();
        assert!(legacy_rec.boot_id.is_none());
        assert!(verify_journal_checksum(&legacy_rec).is_some());

        // New record with 32-char hex boot_id matching daemon journal_io.rs byte order.
        let boot_bytes: [u8; 16] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let boot_hex = "0123456789abcdeffedcba9876543210";
        let mut boot_payload = Vec::new();
        boot_payload.extend_from_slice(&schema_version.to_le_bytes());
        boot_payload.extend_from_slice(&tx_id.to_le_bytes());
        boot_payload.extend_from_slice(&boot_bytes);
        boot_payload.extend_from_slice(&entry_json);
        let boot_csum = journal_fnv1a_64(&boot_payload);
        let boot_line = format!(
            "{{\"schema_version\":{schema_version},\"tx_id\":{tx_id},\"checksum_fnv64\":{boot_csum},\"boot_id\":\"{boot_hex}\",\"entry\":{entry_str}}}"
        );
        let boot_rec: CliJournalRecordLine = serde_json::from_str(&boot_line).unwrap();
        assert_eq!(boot_rec.boot_id.as_deref(), Some(boot_hex));
        assert_eq!(verify_journal_checksum(&boot_rec), Some(Some(boot_bytes)));

        // Invalid boot_id hex length or non-hex digits must fail verification.
        let mut bad_len = serde_json::from_str::<CliJournalRecordLine>(&boot_line).unwrap();
        bad_len.boot_id = Some("0123".to_string());
        assert!(verify_journal_checksum(&bad_len).is_none());

        let mut bad_hex = serde_json::from_str::<CliJournalRecordLine>(&boot_line).unwrap();
        bad_hex.boot_id = Some("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".to_string());
        assert!(verify_journal_checksum(&bad_hex).is_none());

        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        // Regression: mismatched boot_id within same tx_id must be flagged as Torn.
        let tmp_guard = TempDirGuard(std::env::temp_dir().join(format!(
            "ucc_cli_journal_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )));
        let tmp_dir = &tmp_guard.0;
        let _ = std::fs::create_dir_all(tmp_dir);
        let make_line = |tx_id: u64,
                         boot_bytes: [u8; 16],
                         boot_hex: &str,
                         state: ucc_contracts::WriteState| {
            let e = ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(1),
                resource: ucc_contracts::ResourceKey::new("fan:0"),
                expected_resource_rev: 0,
                baseline_value: ucc_contracts::ResourceValue::U64(0),
                target_value: ucc_contracts::ResourceValue::U64(50),
                state,
            };
            let ej = serde_json::to_vec(&e).unwrap();
            let es = std::str::from_utf8(&ej).unwrap();
            let mut payload = Vec::new();
            payload.extend_from_slice(&schema_version.to_le_bytes());
            payload.extend_from_slice(&tx_id.to_le_bytes());
            payload.extend_from_slice(&boot_bytes);
            payload.extend_from_slice(&ej);
            let csum = journal_fnv1a_64(&payload);
            format!(
                "{{\"schema_version\":{schema_version},\"tx_id\":{tx_id},\"checksum_fnv64\":{csum},\"boot_id\":\"{boot_hex}\",\"entry\":{es}}}\n"
            )
        };
        let p_boot = tmp_dir.join("boot_mismatch.jsonl");
        let b1 = [0x11u8; 16];
        let b2 = [0x22u8; 16];
        let content_boot = format!(
            "{}{}",
            make_line(
                7,
                b1,
                "11111111111111111111111111111111",
                ucc_contracts::WriteState::Dispatched
            ),
            make_line(
                7,
                b2,
                "22222222222222222222222222222222",
                ucc_contracts::WriteState::ConfirmedApplied
            ),
        );
        std::fs::write(&p_boot, content_boot).unwrap();
        assert!(matches!(
            inspect_journal_paths(std::slice::from_ref(&p_boot)),
            JournalCheckOutcome::Torn(_)
        ));
        let _ = std::fs::remove_file(&p_boot);

        // Regression: illegal WriteState transition (CompensationFailed -> ConfirmedApplied) must be Torn.
        let p_dag = tmp_dir.join("dag_violation.jsonl");
        let content_dag = format!(
            "{}{}",
            make_line(
                8,
                b1,
                "11111111111111111111111111111111",
                ucc_contracts::WriteState::CompensationFailed
            ),
            make_line(
                8,
                b1,
                "11111111111111111111111111111111",
                ucc_contracts::WriteState::ConfirmedApplied
            ),
        );
        std::fs::write(&p_dag, content_dag).unwrap();
        assert!(matches!(
            inspect_journal_paths(std::slice::from_ref(&p_dag)),
            JournalCheckOutcome::Torn(_)
        ));
        let _ = std::fs::remove_file(&p_dag);

        // R8-R7-01: Dispatched -> Superseded without compensation must be treated as Torn.
        let p_disp = tmp_dir.join("tx_journal_dispatched_superseded.jsonl");
        let content_disp = format!(
            "{}\n{}\n",
            make_line(
                9,
                b1,
                "11111111111111111111111111111111",
                ucc_contracts::WriteState::Dispatched
            ),
            make_line(
                9,
                b1,
                "11111111111111111111111111111111",
                ucc_contracts::WriteState::Superseded
            ),
        );
        std::fs::write(&p_disp, content_disp).unwrap();
        assert!(matches!(
            inspect_journal_paths(std::slice::from_ref(&p_disp)),
            JournalCheckOutcome::Torn(_)
        ));
        let _ = std::fs::remove_file(&p_disp);

        // W6-03: NotStarted entries must be excluded from unresolved resource sets to match
        // TxJournal::classify_unresolved:
        // (a) ConfirmedApplied(fan:0) + NotStarted(fan:1) cleared once a later commit covers fan:0.
        let make_line_res = |tx_id: u64,
                             op_id: u64,
                             res: &str,
                             state: ucc_contracts::WriteState| {
            let e = ucc_contracts::JournalEntry {
                op_id: ucc_contracts::OpId(op_id),
                resource: ucc_contracts::ResourceKey::new(res),
                expected_resource_rev: 0,
                baseline_value: ucc_contracts::ResourceValue::U64(0),
                target_value: ucc_contracts::ResourceValue::U64(50),
                state,
            };
            let ej = serde_json::to_vec(&e).unwrap();
            let es = std::str::from_utf8(&ej).unwrap();
            let mut payload = Vec::new();
            payload.extend_from_slice(&schema_version.to_le_bytes());
            payload.extend_from_slice(&tx_id.to_le_bytes());
            payload.extend_from_slice(&b1);
            payload.extend_from_slice(&ej);
            let csum = journal_fnv1a_64(&payload);
            format!(
                "{{\"schema_version\":{schema_version},\"tx_id\":{tx_id},\"checksum_fnv64\":{csum},\"boot_id\":\"11111111111111111111111111111111\",\"entry\":{es}}}\n"
            )
        };
        let p_not_started_cleared = tmp_dir.join("tx_journal_not_started_cleared.jsonl");
        let content_ns_cleared = format!(
            "{}{}{}",
            make_line_res(10, 1, "fan:0", ucc_contracts::WriteState::ConfirmedApplied),
            make_line_res(10, 2, "fan:1", ucc_contracts::WriteState::NotStarted),
            make_line_res(11, 1, "fan:0", ucc_contracts::WriteState::ConfirmedApplied),
        );
        std::fs::write(&p_not_started_cleared, content_ns_cleared).unwrap();
        assert!(matches!(
            inspect_journal_paths(std::slice::from_ref(&p_not_started_cleared)),
            JournalCheckOutcome::Clean
        ));
        let _ = std::fs::remove_file(&p_not_started_cleared);

        // (b) NotStarted-only tx yields empty res_set -> cannot be silently cleared by later commits.
        let p_not_started_only = tmp_dir.join("tx_journal_not_started_only.jsonl");
        let content_ns_only = format!(
            "{}{}",
            make_line_res(12, 1, "fan:0", ucc_contracts::WriteState::NotStarted),
            make_line_res(13, 1, "fan:0", ucc_contracts::WriteState::ConfirmedApplied),
        );
        std::fs::write(&p_not_started_only, content_ns_only).unwrap();
        assert!(matches!(
            inspect_journal_paths(std::slice::from_ref(&p_not_started_only)),
            JournalCheckOutcome::Torn(_)
        ));
        let _ = std::fs::remove_file(&p_not_started_only);

        let mut tampered = serde_json::from_str::<CliJournalRecordLine>(&boot_line).unwrap();
        tampered.boot_id = Some("ffffffffffffffffffffffffffffffff".to_string());
        assert!(verify_journal_checksum(&tampered).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn r1_03_normalize_abs_path_resolves_symlink_with_nonexistent_and_parent_dir(
    ) -> Result<(), String> {
        struct TempDirGuard(PathBuf);
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let base = std::env::temp_dir().join(format!(
            "ucc_cli_r1_03_norm_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _tmp_guard = TempDirGuard(base.clone());
        let real_dir = base.join("real_target");
        let real_sub = real_dir.join("sub");
        let link_dir = base.join("link_to_target");
        let link_sub = base.join("link_to_sub");
        let dangling_link = base.join("dangling_to_missing_sub");
        std::fs::create_dir_all(&real_sub).map_err(|e| format!("create_dir_all failed: {e}"))?;
        std::os::unix::fs::symlink(&real_dir, &link_dir)
            .map_err(|e| format!("symlink link_dir failed: {e}"))?;
        std::os::unix::fs::symlink(&real_sub, &link_sub)
            .map_err(|e| format!("symlink link_sub failed: {e}"))?;
        std::os::unix::fs::symlink(real_dir.join("missing_sub"), &dangling_link)
            .map_err(|e| format!("symlink dangling_link failed: {e}"))?;

        let canon_real_dir = std::fs::canonicalize(&real_dir)
            .map_err(|e| format!("canonicalize real_dir failed: {e}"))?;
        let expected = canon_real_dir.join("settings.json");

        // Case 1: <symlink>/nonexistent/../settings.json must resolve <symlink> before collapsing `..`.
        let p1 = link_dir
            .join("nonexistent")
            .join("..")
            .join("settings.json");
        assert_eq!(normalize_abs_path(&p1), expected);

        // Case 2: <symlink>/a/b/../../settings.json with multiple nonexistent segments.
        let p2 = link_dir
            .join("a")
            .join("b")
            .join("..")
            .join("..")
            .join("settings.json");
        assert_eq!(normalize_abs_path(&p2), expected);

        // Case 3: <symlink_to_sub>/../settings.json must resolve symlink first, then pop `sub`.
        let p3 = link_sub.join("..").join("settings.json");
        assert_eq!(normalize_abs_path(&p3), expected);

        // Case 4: dangling symlink to <real_dir>/missing_sub followed by ../settings.json.
        let p4 = dangling_link.join("..").join("settings.json");
        assert_eq!(normalize_abs_path(&p4), expected);

        // Case 5: parent-dir traversal above root stays anchored at root.
        let p5 = PathBuf::from("/../../etc/ucc/settings.json");
        let norm_etc_ucc = normalize_abs_path(std::path::Path::new("/etc/ucc"));
        assert_eq!(normalize_abs_path(&p5), norm_etc_ucc.join("settings.json"));

        // Case 6: symlink pointing to /etc/ucc with nonexistent/../settings.json is detected as live system config.
        let link_etc = base.join("link_to_etc_ucc");
        std::os::unix::fs::symlink("/etc/ucc", &link_etc)
            .map_err(|e| format!("symlink link_etc failed: {e}"))?;
        let disguised = link_etc
            .join("nonexistent")
            .join("..")
            .join("settings.json");
        assert!(is_live_system_config_target(Some(&disguised)));

        Ok(())
    }
}
