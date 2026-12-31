// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI definition with clap, subcommands, aliases, completions, and manpages.

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// Maximum duration accepted by `--for` (24 hours, aligned with `ucc_contracts::MAX_LEASE_TTL_MS`).
pub const MAX_PROFILE_DURATION_SECS: u64 = ucc_contracts::MAX_LEASE_TTL_MS / 1_000;

/// Maximum polling interval accepted by `ucc-cli monitor --interval` (24 hours).
pub const MAX_MONITOR_INTERVAL_SECS: u64 = 86_400;

/// Parse a human-friendly positive duration (`30s`, `5m`, `1h30m`, `500ms`, or plain seconds).
pub fn parse_duration_arg(raw: &str) -> Result<Duration, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("duration cannot be empty".to_string());
    }
    if !s.as_bytes()[0].is_ascii_digit() {
        return Err(format!("invalid duration '{raw}'"));
    }
    if s.bytes().all(|b| b.is_ascii_digit()) {
        let secs = s
            .parse::<u64>()
            .map_err(|_| format!("duration '{raw}' too large"))?;
        if secs == 0 {
            return Err("duration must be > 0".to_string());
        }
        if secs > MAX_PROFILE_DURATION_SECS {
            return Err(format!(
                "duration '{raw}' exceeds maximum of {MAX_PROFILE_DURATION_SECS}s (24 hours)"
            ));
        }
        return Ok(Duration::from_secs(secs));
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_ms: u128 = 0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            return Err(format!("invalid duration '{raw}'"));
        }
        let val: u128 = s[num_start..i]
            .parse()
            .map_err(|_| format!("invalid number in duration '{raw}'"))?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[unit_start..i];
        let mult_ms: u128 = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            _ => return Err(format!("unsupported duration unit '{unit}' in '{raw}'")),
        };
        let part_ms = val
            .checked_mul(mult_ms)
            .ok_or_else(|| format!("duration '{raw}' overflows"))?;
        total_ms = total_ms
            .checked_add(part_ms)
            .ok_or_else(|| format!("duration '{raw}' overflows"))?;
    }
    if total_ms == 0 {
        return Err("duration must be > 0".to_string());
    }
    let max_ms = u128::from(MAX_PROFILE_DURATION_SECS) * 1_000;
    if total_ms > max_ms {
        return Err(format!(
            "duration '{raw}' exceeds maximum of {MAX_PROFILE_DURATION_SECS}s (24 hours)"
        ));
    }
    let secs = (total_ms / 1_000) as u64;
    let sub_ms = (total_ms % 1_000) as u32;
    Ok(Duration::new(secs, sub_ms * 1_000_000))
}

/// Target platform label for portable configuration export.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPlatformArg {
    #[value(name = "auto")]
    Auto,
    #[value(name = "linux")]
    Linux,
    #[value(name = "windows")]
    Windows,
}

/// Validate a JSON argument locally before attempting a D-Bus call.
pub fn parse_valid_json(raw: &str) -> Result<String, String> {
    if raw.len() > ucc_dbus::MAX_JSON_PAYLOAD_BYTES {
        return Err(format!(
            "JSON payload exceeds maximum size of {} bytes",
            ucc_dbus::MAX_JSON_PAYLOAD_BYTES
        ));
    }
    serde_json::from_str::<serde::de::IgnoredAny>(raw)
        .map(|_| raw.to_string())
        .map_err(|e| format!("invalid JSON: {e}"))
}

/// Validate water cooler pump voltage code (0=11V High, 2=7V Low, 3=8V Med, 4=Off; 1=12V rejected).
pub fn validate_pump_code(code: i32) -> Result<i32, String> {
    if ucc_dbus::is_valid_pump_voltage_code(code) {
        Ok(code)
    } else {
        Err(format!(
            "invalid pump voltage code {code} (allowed: 0=11V High, 2=7V Low, 3=8V Med, 4=Off; 1=12V rejected)"
        ))
    }
}

/// Parse and validate water cooler pump voltage code from CLI input.
pub fn parse_pump_code(raw: &str) -> Result<i32, String> {
    let code: i32 = raw
        .parse()
        .map_err(|e| format!("invalid pump voltage code '{raw}': {e}"))?;
    validate_pump_code(code)
}

/// Power state keys accepted by `statemap set`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerStateArg {
    #[value(name = "power_ac")]
    PowerAc,
    #[value(name = "power_bat")]
    PowerBat,
    #[value(name = "power_wc")]
    PowerWc,
    #[value(name = "power_type_c")]
    PowerTypeC,
}

impl PowerStateArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PowerAc => "power_ac",
            Self::PowerBat => "power_bat",
            Self::PowerWc => "power_wc",
            Self::PowerTypeC => "power_type_c",
        }
    }
}

impl fmt::Display for PowerStateArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<&str> for PowerStateArg {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

/// Manual power modes accepted by `power mode`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerModeArg {
    #[value(name = "auto")]
    Auto,
    #[value(name = "ac")]
    Ac,
    #[value(name = "type_c", alias = "type-c")]
    TypeC,
    #[value(name = "bat")]
    Bat,
}

impl PowerModeArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ac => "ac",
            Self::TypeC => "type_c",
            Self::Bat => "bat",
        }
    }
}

impl fmt::Display for PowerModeArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<&str> for PowerModeArg {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "ucc-cli",
    about = "Command-line interface for ucc-rusted (Uniwill/Clevo/TUXEDO Control Center)",
    version,
    disable_version_flag = true,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Print version
    #[arg(short = 'v', short_alias = 'V', long = "version", action = clap::ArgAction::Version)]
    pub version: Option<bool>,

    /// Output structured JSON instead of human-readable text
    #[arg(short = 'j', long = "json", global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum Commands {
    /// Print a full system dashboard (CPU, GPU, fans, hardware, water cooler, charging)
    Status,

    /// Continuously print telemetry summary (temperature, frequency, power, fans)
    #[command(visible_alias = "mon")]
    Monitor(MonitorArgs),

    /// Performance and power profile management
    #[command(visible_alias = "prof")]
    Profile {
        #[command(subcommand)]
        action: Option<ProfileAction>,
    },

    /// Power-state to profile mapping (AC, Battery, Type-C, Water Cooler)
    #[command(visible_alias = "state-map")]
    Statemap {
        #[command(subcommand)]
        action: Option<StatemapAction>,
    },

    /// Fan profiles and curve management
    Fan {
        #[command(subcommand)]
        action: Option<FanAction>,
    },

    /// Keyboard backlight configuration and profiles
    #[command(visible_alias = "kb")]
    Keyboard {
        #[command(subcommand)]
        action: Option<KeyboardAction>,
    },

    /// Liquid cooling (LCT) water cooler status and control
    #[command(visible_aliases = ["watercooler", "wc"])]
    Cooler {
        #[command(subcommand)]
        action: Option<CoolerAction>,
    },

    /// Battery charging profile and threshold management
    #[command(visible_alias = "charge")]
    Charging {
        #[command(subcommand)]
        action: Option<ChargingAction>,
    },

    /// CPU frequency limits, governors, EPP, and core telemetry
    Cpu {
        #[command(subcommand)]
        action: Option<CpuAction>,
    },

    /// Discrete and integrated GPU sensors, utilization, and power limits
    Gpu,

    /// NVIDIA dGPU clock offsets, locked clocks, and V/F curve undervolting
    #[command(name = "dgpu-tuning", visible_alias = "gpu-tuning")]
    DgpuTuning {
        #[command(subcommand)]
        action: crate::commands::dgpu_tuning::DgpuTuningAction,
    },

    /// View ODM power limits (PL1, PL2, PL4)
    #[command(visible_alias = "odm")]
    PowerLimits,

    /// Query or set display brightness (0-100)
    #[command(visible_alias = "br")]
    Brightness {
        #[command(subcommand)]
        action: BrightnessAction,
    },

    /// Query or toggle software webcam switch
    Webcam {
        #[command(subcommand)]
        action: ToggleAction,
    },

    /// Query or toggle Fn-Lock status
    #[command(visible_alias = "fn-lock")]
    Fnlock {
        #[command(subcommand)]
        action: ToggleAction,
    },

    /// Lightbar RGB animation modes, colors, and triggers
    Lightbar {
        #[command(subcommand)]
        action: crate::commands::lightbar::LightbarAction,
    },

    /// Extended EC features (status, diagnostics, cpu-load, locks, drain, fan-switch, TCC)
    Ec {
        #[command(subcommand)]
        action: crate::commands::ec::EcAction,
    },

    /// Display MUX state and boot mode control
    Mux {
        #[command(subcommand)]
        action: crate::commands::mux::MuxAction,
    },

    /// Combined daemon and EC diagnostics
    Diagnostics,

    /// Migrate v1.2 settings to Schema v2 or roll back
    Migrate(crate::commands::migrate::MigrateArgs),

    /// Connected power device status and scanning
    Devices {
        #[command(subcommand)]
        action: DevicesAction,
    },

    /// Power policy and manual power mode switching
    Power {
        #[command(subcommand)]
        action: PowerAction,
    },

    /// Hardware WMI hotkey remapping (mode_button, fn_f2, fn_f4, fn_f6, fn_f7, camera, fan_boost)
    #[command(visible_alias = "hotkey")]
    Hotkeys {
        #[command(subcommand)]
        action: HotkeysAction,
    },

    /// Launch a command (e.g. Steam `%command%`) with an optional temporary profile
    Run(RunArgs),

    /// Export UCC configuration to a portable Linux/Windows 11 bundle
    Export(ExportArgs),

    /// Import a portable Linux/Windows 11 configuration bundle or settings JSON
    Import(ImportArgs),

    /// Reset manual overrides back to a safe balanced state
    Reset(ResetArgs),

    /// Generate shell completion scripts (bash, zsh, fish, powershell, elvish)
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Generate groff man page to stdout
    Man,

    /// Show version information
    Version,
}

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    /// Optional profile ID to activate while the child command runs
    #[arg(short = 'p', long = "profile", value_name = "PROFILE_ID")]
    pub profile: Option<String>,

    /// Command and arguments to execute (use `--` before `%command%` in Steam)
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

#[derive(Args, Debug, Clone)]
pub struct ExportArgs {
    /// Output file path (prints to stdout if omitted)
    #[arg(short = 'o', long = "output", value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Platform metadata label (`auto`, `linux`, `windows`)
    #[arg(long = "platform", value_enum, default_value_t = ExportPlatformArg::Auto)]
    pub platform: ExportPlatformArg,

    /// Optional explicit settings.json source path
    #[arg(long = "config", value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Target schema version (`1.2` default, or `1.0`)
    #[arg(long = "schema", default_value = "1.2")]
    pub schema: String,
}

#[derive(Args, Debug, Clone)]
pub struct ImportArgs {
    /// Input portable bundle or settings JSON path
    pub input: PathBuf,

    /// Optional explicit settings.json destination path
    #[arg(long = "config", value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Explicitly downgrade imported settings to schema v1.0
    #[arg(long = "downgrade-to-v1-0")]
    pub downgrade_to_v1_0: bool,

    /// Validate without writing changes
    #[arg(long = "dry-run")]
    pub dry_run: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ResetArgs {
    /// Confirm reverting manual fan overrides and activating the safe balanced profile
    #[arg(long = "safe")]
    pub safe: bool,
}

#[derive(Args, Debug, Clone)]
pub struct MonitorArgs {
    /// Number of iterations to sample (0 = infinite)
    #[arg(
        short = 'n',
        long = "count",
        default_value_t = 0,
        value_parser = clap::value_parser!(i32).range(0..)
    )]
    pub count: i32,

    /// Polling interval in seconds (1..=86400)
    #[arg(
        short = 'i',
        long = "interval",
        default_value_t = 2,
        value_parser = clap::value_parser!(u64).range(1..=MAX_MONITOR_INTERVAL_SECS)
    )]
    pub interval: u64,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ProfileAction {
    /// List all built-in and custom profiles
    #[command(visible_alias = "ls")]
    List,

    /// Get active profile or profile by ID as JSON
    #[command(visible_aliases = ["show", "active"])]
    Get {
        /// Profile ID (defaults to currently active profile if omitted)
        id: Option<String>,
    },

    /// Activate profile by ID (optionally for a bounded duration with `--for`)
    #[command(visible_alias = "activate")]
    Set {
        /// Profile ID to activate
        id: String,
        /// Optional temporary duration (e.g. `15m`, `2h`, `30s`); restores previous profile on expiry
        #[arg(long = "for", value_name = "DURATION", value_parser = parse_duration_arg)]
        duration: Option<Duration>,
    },

    /// Show built-in default profiles
    #[command(visible_alias = "default")]
    Defaults,

    /// Show custom user profiles
    #[command(visible_alias = "custom")]
    Customs,

    /// Apply profile from JSON string
    Apply {
        /// Profile JSON string
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },

    /// Save custom profile from JSON string
    #[command(visible_alias = "create")]
    Save {
        /// Profile JSON string
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },

    /// Delete custom profile by ID
    #[command(visible_aliases = ["del", "rm"])]
    Delete {
        /// Profile ID to delete
        id: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum StatemapAction {
    /// Get current state mapping and feature settings
    #[command(visible_alias = "show")]
    Get,

    /// Bind profile to power state (power_ac, power_bat, power_wc, power_type_c)
    Set {
        /// Power state name
        #[arg(value_enum)]
        state: PowerStateArg,
        /// Profile ID
        profile_id: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum FanAction {
    /// List available fan profiles
    #[command(visible_alias = "ls")]
    List,

    /// Show fan curve points for given profile ID
    #[command(visible_alias = "show")]
    Get {
        /// Fan profile ID
        id: String,
    },

    /// Activate fan profile by ID
    #[command(visible_alias = "activate")]
    Set {
        /// Fan profile ID
        id: String,
    },

    /// Apply fan curve tables from JSON
    Apply {
        /// Fan profiles JSON
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },

    /// Revert fan profiles to profile defaults
    Revert,
}

#[derive(Subcommand, Debug, Clone)]
pub enum KeyboardAction {
    /// Show keyboard backlight capabilities (zones, modes, colors)
    #[command(visible_alias = "caps")]
    Info,

    /// Show current keyboard backlight state
    #[command(visible_alias = "show")]
    Get,

    /// Apply keyboard backlight configuration JSON
    Set {
        /// Backlight JSON string
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },

    /// Set solid RGB color and optional brightness across all zones
    Color {
        /// Red channel (0-255)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        r: i32,
        /// Green channel (0-255)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        g: i32,
        /// Blue channel (0-255)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        b: i32,
        /// Optional zone brightness (0-255, default 128)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        brightness: Option<i32>,
    },

    /// List saved keyboard backlight profiles
    #[command(visible_aliases = ["profile-list", "ls"])]
    Profiles,

    /// Activate keyboard profile by ID
    #[command(visible_alias = "use")]
    Activate {
        /// Keyboard profile ID
        id: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum CoolerAction {
    /// Show water cooler status, pump level, and fan speed
    Status,

    /// Enable water cooler connection
    #[command(visible_alias = "on")]
    Enable,

    /// Disable water cooler connection
    #[command(visible_alias = "off")]
    Disable,

    /// Set water cooler fan speed percentage (0-100)
    Fan {
        /// Duty cycle percent (0-100)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=100))]
        percent: i32,
    },

    /// Set water cooler pump voltage/level code (0=11V High, 2=7V Low, 3=8V Med, 4=Off; 1=12V rejected)
    Pump {
        /// Voltage/speed code (0=11V High, 2=7V Low, 3=8V Med, 4=Off)
        #[arg(value_parser = parse_pump_code)]
        code: i32,
    },

    /// Set water cooler LED RGB and mode
    Led {
        /// Red (0-255)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        r: i32,
        /// Green (0-255)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        g: i32,
        /// Blue (0-255)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=255))]
        b: i32,
        /// Mode (0=static, 1=breathe, 2=colorful, 3=breathe_color)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=3))]
        mode: i32,
    },

    /// Turn off water cooler LED
    #[command(visible_alias = "led_off")]
    LedOff,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ChargingAction {
    /// Show current charging profile, priorities, and thresholds
    Status,

    /// Set active charging profile descriptor
    #[command(visible_alias = "set_profile")]
    SetProfile {
        /// Profile descriptor (e.g. standard, balanced, full)
        profile: String,
    },

    /// Set charging priority descriptor
    #[command(visible_alias = "set_priority")]
    SetPriority {
        /// Priority descriptor
        priority: String,
    },

    /// Set battery charge start and end thresholds (percent)
    #[command(visible_alias = "set_thresholds")]
    SetThresholds {
        /// Start charging threshold % (20-95)
        #[arg(value_parser = clap::value_parser!(i32).range(
            i64::from(*ucc_dbus::CHARGE_START_THRESHOLD_RANGE.start())
                ..=i64::from(*ucc_dbus::CHARGE_START_THRESHOLD_RANGE.end())
        ))]
        start: i32,
        /// End / stop charging threshold % (20-100)
        #[arg(value_parser = clap::value_parser!(i32).range(
            i64::from(*ucc_dbus::CHARGE_END_THRESHOLD_RANGE.start())
                ..=i64::from(*ucc_dbus::CHARGE_END_THRESHOLD_RANGE.end())
        ))]
        end: i32,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum CpuAction {
    /// Show CPU core count, frequencies, governors, and EPP
    Status,

    /// Query or set CPU scaling governor
    Governor {
        /// Governor name to set (optional)
        name: Option<String>,
    },

    /// Query or set Energy Performance Preference (EPP)
    Epp {
        /// EPP preference to set (optional)
        preference: Option<String>,
    },

    /// Set CPU minimum and maximum frequency limits (MHz)
    Frequency {
        /// Min frequency in MHz
        #[arg(value_parser = clap::value_parser!(i32).range(0..))]
        min: i32,
        /// Max frequency in MHz
        #[arg(value_parser = clap::value_parser!(i32).range(0..))]
        max: i32,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum BrightnessAction {
    /// Read display brightness percentage (0-100)
    Get,

    /// Set display brightness percentage (0-100)
    Set {
        /// Brightness value (0-100)
        #[arg(value_parser = clap::value_parser!(i32).range(0..=100))]
        value: i32,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ToggleAction {
    /// Read switch status
    Get,

    /// Set switch state (on/off, true/false, 1/0)
    Set {
        /// Desired state
        #[arg(value_parser = parse_toggle_arg)]
        value: String,
    },
}

pub use crate::commands::lightbar::LightbarAction;

#[derive(Subcommand, Debug, Clone)]
pub enum DevicesAction {
    /// Read power device settings
    Get,

    /// Read connected power device status
    Status,

    /// Trigger scan for power devices
    Scan,

    /// Set power device settings from JSON
    Set {
        /// Device settings JSON
        #[arg(id = "payload", value_name = "JSON", value_parser = parse_valid_json)]
        json: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PowerAction {
    /// Read power policy status
    Status,

    /// Set manual power mode (auto, ac, type_c, bat)
    Mode {
        /// Mode name
        #[arg(value_enum)]
        mode: PowerModeArg,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyKeyArg {
    #[value(name = "mode_button")]
    ModeButton,
    #[value(name = "fn_f2")]
    FnF2,
    #[value(name = "fn_f4")]
    FnF4,
    #[value(name = "fn_f6")]
    FnF6,
    #[value(name = "fn_f7")]
    FnF7,
    #[value(name = "camera")]
    Camera,
    #[value(name = "fan_boost")]
    FanBoost,
}

impl HotkeyKeyArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModeButton => "mode_button",
            Self::FnF2 => "fn_f2",
            Self::FnF4 => "fn_f4",
            Self::FnF6 => "fn_f6",
            Self::FnF7 => "fn_f7",
            Self::Camera => "camera",
            Self::FanBoost => "fan_boost",
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyActionArg {
    #[value(name = "default")]
    Default,
    #[value(name = "firmware")]
    Firmware,
    #[value(name = "disabled")]
    Disabled,
    #[value(name = "lock_screen")]
    LockScreen,
    #[value(name = "cycle_profiles")]
    CycleProfiles,
    #[value(name = "toggle_custom_max")]
    ToggleCustomMax,
    #[value(name = "toggle_webcam")]
    ToggleWebcam,
    #[value(name = "toggle_win_lock")]
    ToggleWinLock,
    #[value(name = "emit_key_f13")]
    EmitKeyF13,
    #[value(name = "emit_key_f14")]
    EmitKeyF14,
    #[value(name = "emit_key_f15")]
    EmitKeyF15,
    #[value(name = "emit_key_f16")]
    EmitKeyF16,
    #[value(name = "emit_key_f17")]
    EmitKeyF17,
    #[value(name = "emit_key_f18")]
    EmitKeyF18,
    #[value(name = "emit_key_f19")]
    EmitKeyF19,
    #[value(name = "emit_key_f20")]
    EmitKeyF20,
}

impl HotkeyActionArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Firmware => "firmware",
            Self::Disabled => "disabled",
            Self::LockScreen => "lock_screen",
            Self::CycleProfiles => "cycle_profiles",
            Self::ToggleCustomMax => "toggle_custom_max",
            Self::ToggleWebcam => "toggle_webcam",
            Self::ToggleWinLock => "toggle_win_lock",
            Self::EmitKeyF13 => "emit_key_f13",
            Self::EmitKeyF14 => "emit_key_f14",
            Self::EmitKeyF15 => "emit_key_f15",
            Self::EmitKeyF16 => "emit_key_f16",
            Self::EmitKeyF17 => "emit_key_f17",
            Self::EmitKeyF18 => "emit_key_f18",
            Self::EmitKeyF19 => "emit_key_f19",
            Self::EmitKeyF20 => "emit_key_f20",
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum HotkeysAction {
    /// List current mappings for all 7 hardware WMI hotkeys
    #[command(visible_aliases = ["ls", "get", "show"])]
    List,

    /// Remap a hardware hotkey to an action
    Set {
        /// Hardware hotkey identifier
        #[arg(value_enum)]
        key: HotkeyKeyArg,

        /// Action to bind to the hotkey
        #[arg(value_enum)]
        action: HotkeyActionArg,
    },
}

/// Helper to generate shell completion script.
pub fn generate_completions(shell: Shell, out: &mut dyn Write) {
    let mut cmd = Cli::command();
    clap_complete::generate(shell, &mut cmd, "ucc-cli", out);
}

/// Helper to generate groff manpage.
pub fn generate_manpage(out: &mut dyn Write) -> std::io::Result<()> {
    let cmd = Cli::command();
    let man = clap_mangen::Man::new(cmd);
    man.render(out)
}

fn parse_toggle_arg(raw: &str) -> Result<String, String> {
    crate::format::parse_bool_arg(raw).ok_or_else(|| {
        format!("invalid toggle value '{raw}' (expected on/off, true/false, 1/0)")
    })?;
    Ok(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_interval_enforces_upper_bound() {
        assert!(Cli::try_parse_from(["ucc-cli", "monitor", "--interval", "1"]).is_ok());
        assert!(Cli::try_parse_from([
            "ucc-cli",
            "monitor",
            "--interval",
            &MAX_MONITOR_INTERVAL_SECS.to_string(),
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["ucc-cli", "monitor", "--interval", "0"]).is_err());
        assert!(Cli::try_parse_from([
            "ucc-cli",
            "monitor",
            "--interval",
            &(MAX_MONITOR_INTERVAL_SECS + 1).to_string(),
        ])
        .is_err());
        assert!(
            Cli::try_parse_from(["ucc-cli", "monitor", "--interval", &u64::MAX.to_string(),])
                .is_err()
        );
    }

    #[test]
    fn lightbar_notify_dnd_and_boot_lighting_parse_cleanly() {
        use crate::commands::lightbar::{
            is_write_action, LightbarAction, LightbarBootLightingAction,
        };

        let parsed = Cli::try_parse_from(["ucc-cli", "lightbar", "notify"]).ok();
        let Some(Commands::Lightbar { action }) = parsed.and_then(|c| c.command) else {
            panic!("expected lightbar notify command");
        };
        assert_eq!(action, LightbarAction::Notify { dnd: false });
        assert!(is_write_action(&action));

        let parsed_dnd = Cli::try_parse_from(["ucc-cli", "lightbar", "notify", "--dnd"]).ok();
        let Some(Commands::Lightbar { action }) = parsed_dnd.and_then(|c| c.command) else {
            panic!("expected lightbar notify --dnd command");
        };
        assert_eq!(action, LightbarAction::Notify { dnd: true });
        assert!(is_write_action(&action));

        let parsed_get = Cli::try_parse_from(["ucc-cli", "lightbar", "boot-lighting", "get"]).ok();
        let Some(Commands::Lightbar { action }) = parsed_get.and_then(|c| c.command) else {
            panic!("expected lightbar boot-lighting get command");
        };
        assert_eq!(
            action,
            LightbarAction::BootLighting {
                action: LightbarBootLightingAction::Get
            }
        );
        assert!(!is_write_action(&action));

        let payload = r#"{"enabled":true}"#;
        let parsed_set =
            Cli::try_parse_from(["ucc-cli", "lightbar", "boot-lighting", "set", payload]).ok();
        let Some(Commands::Lightbar { action }) = parsed_set.and_then(|c| c.command) else {
            panic!("expected lightbar boot-lighting set command");
        };
        assert_eq!(
            action,
            LightbarAction::BootLighting {
                action: LightbarBootLightingAction::Set {
                    json: payload.to_string()
                }
            }
        );
        assert!(is_write_action(&action));

        assert!(
            Cli::try_parse_from(["ucc-cli", "lightbar", "boot-lighting", "set", "{bad"]).is_err()
        );
    }
}
