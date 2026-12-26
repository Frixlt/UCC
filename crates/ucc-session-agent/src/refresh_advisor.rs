// SPDX-License-Identifier: GPL-3.0-or-later

//! KDE (`kscreen-doctor`) and Hyprland (`hyprctl`) internal display refresh rate advisor.

use serde_json::{json, Value};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshBackend {
    Unsupported,
    Kde,
    Hyprland,
}

impl RefreshBackend {
    pub fn detect_from_env() -> Self {
        let xdg = std::env::var("XDG_CURRENT_DESKTOP").ok();
        let hypr = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok();
        let kde = std::env::var("KDE_SESSION_VERSION").ok();
        Self::detect_from_values(xdg.as_deref(), hypr.as_deref(), kde.as_deref())
    }

    pub fn detect_from_values(
        xdg_current_desktop: Option<&str>,
        hyprland_instance_signature: Option<&str>,
        kde_session_version: Option<&str>,
    ) -> Self {
        if let Some(xdg) = xdg_current_desktop.map(str::trim).filter(|s| !s.is_empty()) {
            if xdg.split(':').any(|p| p.eq_ignore_ascii_case("hyprland")) {
                return Self::Hyprland;
            }
            if xdg.split(':').any(|p| p.eq_ignore_ascii_case("kde")) {
                return Self::Kde;
            }
            return Self::Unsupported;
        }
        if hyprland_instance_signature.is_some_and(|v| !v.trim().is_empty()) {
            return Self::Hyprland;
        }
        if kde_session_version.is_some_and(|v| !v.trim().is_empty()) {
            return Self::Kde;
        }
        Self::Unsupported
    }

    pub fn command_name(&self) -> Option<&'static str> {
        match self {
            Self::Hyprland => Some("hyprctl"),
            Self::Kde => Some("kscreen-doctor"),
            Self::Unsupported => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RefreshPlan {
    pub output: String,
    pub current_mode: String,
    pub target_mode: String,
    pub width: i32,
    pub height: i32,
    pub current_hz: f64,
    pub target_hz: f64,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub scale: Option<f64>,
    pub transform: Option<u8>,
    pub vrr: Option<bool>,
    pub bitdepth: Option<u8>,
}

/// Validates a compositor display output connector name (`1..=128` chars, no leading `-`,
/// `[A-Za-z0-9_-]` only — excludes `.`, `:`, `@`, `+` to prevent `kscreen-doctor` delimiter injection).
pub fn valid_output_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Validates a KDE `kscreen-doctor` mode identifier, rejecting empty, `> 128`,
/// leading `-`, `.`, whitespace, or control characters.
pub fn valid_kde_mode_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.contains('.')
        && s.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

fn valid_mode_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '@' | '+' | '-'))
}

pub fn is_internal_panel(name: &str) -> bool {
    let has_prefix = |p: &str| {
        name.get(..p.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(p))
    };
    has_prefix("edp-")
        || has_prefix("lvds-")
        || has_prefix("dsi-")
        || name.eq_ignore_ascii_case("edp")
        || name.eq_ignore_ascii_case("lvds")
        || name.eq_ignore_ascii_case("dsi")
}

fn nvidia_panel(name: &str, drm_root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return false;
    };
    let suffix = format!("-{name}");
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        if let Some(card) = fname_str.strip_suffix(&suffix) {
            use std::io::Read as _;
            let vendor_path = drm_root.join(card).join("device/vendor");
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.custom_flags(
                    nix::libc::O_NOFOLLOW
                        | nix::libc::O_NONBLOCK
                        | nix::libc::O_NOCTTY
                        | nix::libc::O_CLOEXEC,
                );
            }
            #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC vendor sysfs open
            if let Ok(file) = opts.open(&vendor_path) {
                if file.metadata().is_ok_and(|m| m.is_file()) {
                    let mut vendor = String::new();
                    if file.take(64).read_to_string(&mut vendor).is_ok()
                        && vendor.trim() == "0x10de"
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

pub fn hyprland_configuration(raw_json: &[u8]) -> Option<Value> {
    let Value::Array(arr) = serde_json::from_slice::<Value>(raw_json).ok()? else {
        return None;
    };
    let mut outputs = Vec::with_capacity(arr.len());

    for mut m in arr {
        if m.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let mirror = m.get("mirrorOf").and_then(|v| v.as_str()).unwrap_or("");
        if !mirror.is_empty() && mirror != "none" {
            continue;
        }
        let width = m.get("width").and_then(|v| v.as_i64()).unwrap_or(0);
        let height = m.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
        let cur_hz = m.get("refreshRate").and_then(|v| v.as_f64()).unwrap_or(0.0);

        let avail = m.get("availableModes").and_then(|v| v.as_array());
        let mut modes = Vec::with_capacity(avail.map_or(0, Vec::len));
        let mut best_current: Option<(f64, usize)> = None;
        if let Some(avail) = avail {
            for mode_str in avail.iter().filter_map(|v| v.as_str()) {
                let Some(without_hz) = mode_str.strip_suffix("Hz") else {
                    continue;
                };
                let Some((res_part, hz_part)) = without_hz.split_once('@') else {
                    continue;
                };
                let Some((w_part, h_part)) = res_part.split_once('x') else {
                    continue;
                };
                let (Ok(w), Ok(h), Ok(hz)) = (
                    w_part.parse::<i64>(),
                    h_part.parse::<i64>(),
                    hz_part.parse::<f64>(),
                ) else {
                    continue;
                };
                if w <= 0 || h <= 0 || !hz.is_finite() || hz <= 0.0 {
                    continue;
                }
                let id = format!("{w}x{h}@{hz:.2}");
                if w == width && h == height && cur_hz.is_finite() && cur_hz > 0.0 {
                    let diff = (hz - cur_hz).abs();
                    if diff <= 0.5
                        && best_current
                            .as_ref()
                            .is_none_or(|(best_diff, _)| diff < *best_diff)
                    {
                        best_current = Some((diff, modes.len()));
                    }
                }
                modes.push(json!({
                    "id": id,
                    "refreshRate": hz,
                    "size": { "width": w, "height": h }
                }));
            }
        }

        let current = best_current
            .and_then(|(_, idx)| modes[idx].get("id").and_then(|v| v.as_str()))
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        let dpms = m
            .get("dpmsStatus")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let x = m
            .get("x")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok());
        let y = m
            .get("y")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok());
        let scale = m
            .get("scale")
            .and_then(|v| v.as_f64())
            .filter(|s| s.is_finite() && *s > 0.0);
        let transform = m
            .get("transform")
            .and_then(|v| v.as_u64())
            .and_then(|v| u8::try_from(v).ok())
            .filter(|&t| t <= 7);

        let name_val = m
            .as_object_mut()
            .and_then(|obj| obj.remove("name"))
            .unwrap_or(Value::Null);

        let mut out_obj = serde_json::Map::new();
        out_obj.insert("name".to_string(), name_val);
        out_obj.insert("connected".to_string(), Value::Bool(true));
        out_obj.insert(
            "enabled".to_string(),
            Value::Bool(!current.is_empty() && dpms),
        );
        out_obj.insert("currentModeId".to_string(), Value::String(current));
        out_obj.insert("modes".to_string(), Value::Array(modes));
        if let Some(xv) = x {
            out_obj.insert("x".to_string(), json!(xv));
        }
        if let Some(yv) = y {
            out_obj.insert("y".to_string(), json!(yv));
        }
        if let Some(sv) = scale {
            out_obj.insert("scale".to_string(), json!(sv));
        }
        if let Some(tv) = transform {
            out_obj.insert("transform".to_string(), json!(tv));
        }
        if let Some(vrr) = m.get("vrr").and_then(|v| v.as_bool()) {
            out_obj.insert("vrr".to_string(), json!(vrr));
        }
        if let Some(fmt) = m.get("currentFormat").and_then(|v| v.as_str()) {
            if fmt.contains("2101010") {
                out_obj.insert("bitdepth".to_string(), json!(10u8));
            }
        }
        outputs.push(Value::Object(out_obj));
    }

    Some(json!({ "outputs": outputs }))
}

fn current_mode(output: &Value) -> Option<&Value> {
    let cur_id = output.get("currentModeId")?;
    output
        .get("modes")?
        .as_array()?
        .iter()
        .find(|m| m.get("id") == Some(cur_id))
}

pub struct RefreshAdvisor;

impl RefreshAdvisor {
    pub fn plan(
        configuration: &Value,
        source: &str,
        drm_root: &Path,
        requested_hz: i32,
    ) -> Option<RefreshPlan> {
        if requested_hz <= 0 && !matches!(source, "ac" | "type_c" | "bat") {
            return None;
        }
        let outputs = configuration.get("outputs")?.as_array()?;
        for output in outputs {
            let Some(name) = output.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            if !is_internal_panel(name)
                || !valid_output_name(name)
                || !output
                    .get("connected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                || !output
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            {
                continue;
            }
            let Some(current_mode_id) = output
                .get("currentModeId")
                .and_then(|v| v.as_str())
                .filter(|id| valid_mode_id(id))
            else {
                continue;
            };
            let Some(modes) = output.get("modes").and_then(|v| v.as_array()) else {
                continue;
            };
            let Some(current) = modes
                .iter()
                .find(|m| m.get("id").and_then(|v| v.as_str()) == Some(current_mode_id))
            else {
                continue;
            };
            let Some(size) = current.get("size").and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(w) = size
                .get("width")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok())
            else {
                continue;
            };
            let Some(h) = size
                .get("height")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok())
            else {
                continue;
            };
            let Some(current_hz) = current.get("refreshRate").and_then(|v| v.as_f64()) else {
                continue;
            };
            if w <= 0 || h <= 0 || !current_hz.is_finite() || current_hz <= 0.0 {
                continue;
            }

            let preferred = if requested_hz > 0 {
                requested_hz as f64
            } else if source == "bat" {
                60.0
            } else if nvidia_panel(name, drm_root) {
                300.0
            } else {
                240.0
            };

            let mut selected: Option<(&str, f64)> = None;
            for mode in modes {
                let Some(m_size) = mode.get("size").and_then(|v| v.as_object()) else {
                    continue;
                };
                let mw = m_size
                    .get("width")
                    .and_then(|v| v.as_i64())
                    .and_then(|v| i32::try_from(v).ok())
                    .unwrap_or(0);
                let mh = m_size
                    .get("height")
                    .and_then(|v| v.as_i64())
                    .and_then(|v| i32::try_from(v).ok())
                    .unwrap_or(0);
                if mw != w || mh != h {
                    continue;
                }
                let Some(m_id) = mode
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|id| valid_mode_id(id))
                else {
                    continue;
                };
                let hz = mode
                    .get("refreshRate")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(f64::NAN);
                if !hz.is_finite() || hz <= 0.0 {
                    continue;
                }
                let matches_band = if requested_hz > 0 {
                    (hz - preferred).abs() <= 2.0
                } else if source == "bat" {
                    (hz - 60.0).abs() <= 2.0
                } else {
                    hz > 62.0
                };
                if !matches_band {
                    continue;
                }
                let better = match selected {
                    None => true,
                    Some((_, best_hz)) => {
                        if requested_hz > 0 || source == "bat" {
                            (hz - preferred).abs() < (best_hz - preferred).abs()
                        } else {
                            let cand_in_cap = hz <= preferred + 2.0;
                            let best_in_cap = best_hz <= preferred + 2.0;
                            match (cand_in_cap, best_in_cap) {
                                (true, false) => true,
                                (false, true) => false,
                                _ => hz > best_hz,
                            }
                        }
                    }
                };
                if better {
                    selected = Some((m_id, hz));
                }
            }

            let Some((target_mode_id, best_hz)) = selected else {
                continue;
            };
            if (current_hz - best_hz).abs() < 2.0 {
                continue;
            }
            let x = output
                .get("x")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok());
            let y = output
                .get("y")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok());
            let scale = output
                .get("scale")
                .and_then(|v| v.as_f64())
                .filter(|s| s.is_finite() && *s > 0.0);
            let transform = output
                .get("transform")
                .and_then(|v| v.as_u64())
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&t| t <= 7);
            let vrr = output.get("vrr").and_then(|v| v.as_bool());
            let bitdepth = output
                .get("bitdepth")
                .and_then(|v| v.as_u64())
                .and_then(|v| u8::try_from(v).ok())
                .filter(|&b| b == 10);

            return Some(RefreshPlan {
                output: name.to_string(),
                current_mode: current_mode_id.to_string(),
                target_mode: target_mode_id.to_string(),
                width: w,
                height: h,
                current_hz,
                target_hz: best_hz,
                x,
                y,
                scale,
                transform,
                vrr,
                bitdepth,
            });
        }
        None
    }

    pub fn applied(configuration: &Value, plan: &RefreshPlan) -> bool {
        if plan.width <= 0
            || plan.height <= 0
            || !plan.target_hz.is_finite()
            || plan.target_hz <= 0.0
        {
            return false;
        }
        let Some(outputs) = configuration.get("outputs").and_then(|v| v.as_array()) else {
            return false;
        };
        for output in outputs {
            if output.get("name").and_then(|v| v.as_str()) != Some(&plan.output)
                || !output
                    .get("connected")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                || !output
                    .get("enabled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            {
                continue;
            }
            let Some(mode) = current_mode(output) else {
                continue;
            };
            let Some(size) = mode.get("size").and_then(|v| v.as_object()) else {
                continue;
            };
            let Some(w) = size
                .get("width")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok())
                .filter(|&v| v > 0)
            else {
                continue;
            };
            let Some(h) = size
                .get("height")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok())
                .filter(|&v| v > 0)
            else {
                continue;
            };
            let Some(hz) = mode
                .get("refreshRate")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite() && *v > 0.0)
            else {
                continue;
            };
            if w == plan.width && h == plan.height && (hz - plan.target_hz).abs() < 2.0 {
                return true;
            }
        }
        false
    }

    /// Builds standard backend command arguments (no mandatory Lua `eval` dependency on Hyprland).
    pub fn apply_command_args(backend: RefreshBackend, plan: &RefreshPlan) -> Vec<String> {
        if !valid_output_name(&plan.output) {
            return Vec::new();
        }
        match backend {
            RefreshBackend::Kde => {
                if !valid_kde_mode_id(&plan.target_mode) {
                    return Vec::new();
                }
                vec![format!("output.{}.mode.{}", plan.output, plan.target_mode)]
            }
            RefreshBackend::Hyprland => {
                if plan.width <= 0
                    || plan.height <= 0
                    || !plan.target_hz.is_finite()
                    || plan.target_hz <= 0.0
                {
                    return Vec::new();
                }
                use std::fmt::Write;
                let mut spec = String::with_capacity(plan.output.len() + 64);
                let _ = write!(
                    spec,
                    "{},{}x{}@{:.2},",
                    plan.output, plan.width, plan.height, plan.target_hz
                );
                match (plan.x, plan.y) {
                    (Some(x), Some(y)) => {
                        let _ = write!(spec, "{x}x{y},");
                    }
                    _ => spec.push_str("auto,"),
                }
                match plan.scale {
                    Some(s) if s.is_finite() && s > 0.0 => {
                        let _ = write!(spec, "{s}");
                    }
                    _ => spec.push_str("auto"),
                }
                if let Some(t) = plan.transform {
                    if t != 0 && t <= 7 {
                        let _ = write!(spec, ",transform,{t}");
                    }
                }
                if let Some(bitdepth) = plan.bitdepth {
                    if bitdepth == 10 {
                        spec.push_str(",bitdepth,10");
                    }
                }
                if plan.vrr == Some(true) {
                    spec.push_str(",vrr,1");
                }
                vec!["keyword".to_string(), "monitor".to_string(), spec]
            }
            RefreshBackend::Unsupported => Vec::new(),
        }
    }

    /// Detects whether the current user has a Hyprland Lua configuration (`hyprland.lua`),
    /// where `hyprctl keyword` is rejected in favor of `hyprctl eval 'hl.monitor(...)'`.
    pub fn hyprland_lua_config_present() -> bool {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            let trimmed = xdg.trim();
            let path = Path::new(trimmed);
            if !trimmed.is_empty() && path.is_absolute() {
                #[allow(clippy::disallowed_methods)] // advisory hyprland.lua presence probe
                return path.join("hypr/hyprland.lua").is_file();
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            #[allow(clippy::disallowed_methods)] // advisory hyprland.lua presence probe
            if !trimmed.is_empty()
                && Path::new(trimmed)
                    .join(".config/hypr/hyprland.lua")
                    .is_file()
            {
                return true;
            }
        }
        false
    }

    fn escape_lua_string(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\0' => {}
                c => out.push(c),
            }
        }
        out
    }

    /// Builds `hyprctl eval 'hl.monitor({...})'` arguments for Hyprland 0.55+ Lua configs.
    pub fn hyprland_lua_eval_args(plan: &RefreshPlan) -> Vec<String> {
        if !valid_output_name(&plan.output)
            || plan.width <= 0
            || plan.height <= 0
            || !plan.target_hz.is_finite()
            || plan.target_hz <= 0.0
        {
            return Vec::new();
        }
        use std::fmt::Write;
        let escaped_output = Self::escape_lua_string(&plan.output);
        let mut expr = String::with_capacity(escaped_output.len() + 128);
        let _ = write!(
            expr,
            "hl.monitor({{ output = \"{escaped_output}\", mode = \"{}x{}@{:.2}\", position = ",
            plan.width, plan.height, plan.target_hz
        );
        match (plan.x, plan.y) {
            (Some(x), Some(y)) => {
                let _ = write!(expr, "\"{x}x{y}\", scale = ");
            }
            _ => expr.push_str("\"auto\", scale = "),
        }
        match plan.scale {
            Some(s) if s.is_finite() && s > 0.0 => {
                let _ = write!(expr, "{s}");
            }
            _ => expr.push_str("\"auto\""),
        }
        if let Some(t) = plan.transform {
            if t != 0 && t <= 7 {
                let _ = write!(expr, ", transform = {t}");
            }
        }
        if let Some(bitdepth) = plan.bitdepth {
            if bitdepth == 10 {
                expr.push_str(", bitdepth = 10");
            }
        }
        if plan.vrr == Some(true) {
            expr.push_str(", vrr = true");
        }
        expr.push_str(" })");
        vec!["eval".to_string(), expr]
    }

    /// Returns ordered command-argument candidates for applying `plan`, allowing Hyprland
    /// to support both Lua (`hyprctl eval 'hl.monitor(...)'`) and legacy `hyprlang`
    /// (`hyprctl keyword monitor ...`) with readback verification.
    pub fn apply_command_candidates_for_config(
        backend: RefreshBackend,
        plan: &RefreshPlan,
        prefer_hyprland_lua: bool,
    ) -> Vec<Vec<String>> {
        match backend {
            RefreshBackend::Hyprland => {
                let lua = Self::hyprland_lua_eval_args(plan);
                let legacy = Self::apply_command_args(backend, plan);
                let mut out = Vec::with_capacity(2);
                let pair = if prefer_hyprland_lua {
                    [lua, legacy]
                } else {
                    [legacy, lua]
                };
                for args in pair {
                    if !args.is_empty() {
                        out.push(args);
                    }
                }
                out
            }
            RefreshBackend::Kde => {
                let args = Self::apply_command_args(backend, plan);
                if args.is_empty() {
                    Vec::new()
                } else {
                    vec![args]
                }
            }
            RefreshBackend::Unsupported => Vec::new(),
        }
    }

    /// Returns ordered command-argument candidates using auto-detected Hyprland config type.
    pub fn apply_command_candidates(
        backend: RefreshBackend,
        plan: &RefreshPlan,
    ) -> Vec<Vec<String>> {
        Self::apply_command_candidates_for_config(
            backend,
            plan,
            backend == RefreshBackend::Hyprland && Self::hyprland_lua_config_present(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_refresh_switch_for_battery_and_ac() {
        let cfg = json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "240hz",
                "modes": [
                    { "id": "60hz", "refreshRate": 60.0, "size": { "width": 2560, "height": 1600 } },
                    { "id": "240hz", "refreshRate": 240.0, "size": { "width": 2560, "height": 1600 } }
                ]
            }]
        });

        let p = RefreshAdvisor::plan(&cfg, "bat", Path::new("/nonexistent"), 0).unwrap();
        assert_eq!(p.target_mode, "60hz");
        assert!(!RefreshAdvisor::applied(&cfg, &p));

        let args = RefreshAdvisor::apply_command_args(RefreshBackend::Hyprland, &p);
        assert_eq!(
            args,
            vec!["keyword", "monitor", "eDP-1,2560x1600@60.00,auto,auto"]
        );
    }

    #[test]
    fn hyprland_command_preserves_fractional_hz_position_scale_and_transform() {
        let raw = br#"[{
            "name": "eDP-1",
            "disabled": false,
            "mirrorOf": "none",
            "width": 2560,
            "height": 1600,
            "refreshRate": 143.98,
            "x": 1920,
            "y": 100,
            "scale": 1.333333,
            "transform": 1,
            "dpmsStatus": true,
            "availableModes": ["2560x1600@143.98Hz", "2560x1600@59.94Hz"]
        }]"#;
        let parsed = hyprland_configuration(raw).unwrap();
        let plan = RefreshAdvisor::plan(&parsed, "bat", Path::new("/nonexistent"), 0).unwrap();
        assert_eq!(plan.target_mode, "2560x1600@59.94");
        assert_eq!(plan.x, Some(1920));
        assert_eq!(plan.y, Some(100));
        assert_eq!(plan.scale, Some(1.333333));
        assert_eq!(plan.transform, Some(1));

        let args = RefreshAdvisor::apply_command_args(RefreshBackend::Hyprland, &plan);
        assert_eq!(
            args,
            vec![
                "keyword",
                "monitor",
                "eDP-1,2560x1600@59.94,1920x100,1.333333,transform,1"
            ]
        );

        // transform == 0 omits the ,transform,0 suffix
        let mut plan_t0 = plan.clone();
        plan_t0.transform = Some(0);
        let args_t0 = RefreshAdvisor::apply_command_args(RefreshBackend::Hyprland, &plan_t0);
        assert_eq!(
            args_t0,
            vec![
                "keyword",
                "monitor",
                "eDP-1,2560x1600@59.94,1920x100,1.333333"
            ]
        );

        // Invalid scale falls back to auto
        let mut plan_bad_scale = plan;
        plan_bad_scale.scale = Some(-1.0);
        plan_bad_scale.transform = None;
        let args_bad_scale =
            RefreshAdvisor::apply_command_args(RefreshBackend::Hyprland, &plan_bad_scale);
        assert_eq!(
            args_bad_scale,
            vec!["keyword", "monitor", "eDP-1,2560x1600@59.94,1920x100,auto"]
        );
    }

    #[test]
    fn parses_hyprland_monitors_json_rejects_nonpositive_and_picks_closest_mode() {
        let raw = br#"[{
            "name": "eDP-1",
            "disabled": false,
            "mirrorOf": "none",
            "width": 2560,
            "height": 1600,
            "refreshRate": 144.0,
            "dpmsStatus": true,
            "availableModes": [
                "0x1600@144.00Hz",
                "2560x-1@144.00Hz",
                "2560x1600@0.00Hz",
                "2560x1600@-60.00Hz",
                "2560x1600@143.95Hz",
                "2560x1600@144.40Hz",
                "2560x1600@60.00Hz"
            ]
        }]"#;
        let parsed = hyprland_configuration(raw).unwrap();
        let outputs = parsed["outputs"].as_array().unwrap();
        assert_eq!(outputs.len(), 1);
        // Closest to 144.0 within <= 0.5 Hz is 143.95 (diff 0.05), not last-wins 144.40 (diff 0.40)
        assert_eq!(outputs[0]["currentModeId"], "2560x1600@143.95");
        let modes = outputs[0]["modes"].as_array().unwrap();
        assert_eq!(modes.len(), 3);
    }

    #[test]
    fn ac_band_supports_75hz_90hz_and_360hz_panels() {
        let drm = Path::new("/nonexistent");
        // 75Hz panel
        let cfg_75 = json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "60",
                "modes": [
                    { "id": "60", "refreshRate": 60.0, "size": { "width": 1920, "height": 1080 } },
                    { "id": "75", "refreshRate": 75.0, "size": { "width": 1920, "height": 1080 } }
                ]
            }]
        });
        let p75 = RefreshAdvisor::plan(&cfg_75, "ac", drm, 0).unwrap();
        assert_eq!(p75.target_mode, "75");

        // 90Hz panel
        let cfg_90 = json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "60",
                "modes": [
                    { "id": "60", "refreshRate": 60.0, "size": { "width": 2880, "height": 1800 } },
                    { "id": "90", "refreshRate": 90.0, "size": { "width": 2880, "height": 1800 } }
                ]
            }]
        });
        let p90 = RefreshAdvisor::plan(&cfg_90, "ac", drm, 0).unwrap();
        assert_eq!(p90.target_mode, "90");

        // 360Hz-only high-refresh panel falls back to 360Hz when no mode <= 242Hz exists
        let cfg_360 = json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "60",
                "modes": [
                    { "id": "60", "refreshRate": 60.0, "size": { "width": 1920, "height": 1080 } },
                    { "id": "360", "refreshRate": 360.0, "size": { "width": 1920, "height": 1080 } }
                ]
            }]
        });
        let p360 = RefreshAdvisor::plan(&cfg_360, "ac", drm, 0).unwrap();
        assert_eq!(p360.target_mode, "360");

        // When both 240Hz (within preferred + 2) and 360Hz exist, prefer 240Hz
        let cfg_240_360 = json!({
            "outputs": [{
                "name": "eDP-1",
                "connected": true,
                "enabled": true,
                "currentModeId": "60",
                "modes": [
                    { "id": "60", "refreshRate": 60.0, "size": { "width": 1920, "height": 1080 } },
                    { "id": "240", "refreshRate": 240.0, "size": { "width": 1920, "height": 1080 } },
                    { "id": "360", "refreshRate": 360.0, "size": { "width": 1920, "height": 1080 } }
                ]
            }]
        });
        let p240 = RefreshAdvisor::plan(&cfg_240_360, "ac", drm, 0).unwrap();
        assert_eq!(p240.target_mode, "240");
    }

    #[test]
    fn validators_reject_delimiters_leading_dash_and_control_chars() {
        assert!(valid_output_name("eDP-1"));
        assert!(valid_output_name("DSI_0"));
        assert!(!valid_output_name(""));
        assert!(!valid_output_name("-eDP-1"));
        assert!(!valid_output_name("eDP-1.enable"));
        assert!(!valid_output_name("eDP-1:0"));
        assert!(!valid_output_name("eDP-1@60"));
        assert!(!valid_output_name("eDP-1+1"));
        assert!(!valid_output_name(&"a".repeat(129)));

        assert!(valid_kde_mode_id("1"));
        assert!(valid_kde_mode_id("mode-60"));
        assert!(!valid_kde_mode_id(""));
        assert!(!valid_kde_mode_id("-mode"));
        assert!(!valid_kde_mode_id("60.00"));
        assert!(!valid_kde_mode_id("mode 60"));
        assert!(!valid_kde_mode_id("mode\n60"));
        assert!(!valid_kde_mode_id(&"m".repeat(129)));

        let bad_kde_plan = RefreshPlan {
            output: "eDP-1".to_string(),
            current_mode: "1".to_string(),
            target_mode: "60.enable".to_string(),
            width: 1920,
            height: 1080,
            current_hz: 120.0,
            target_hz: 60.0,
            x: None,
            y: None,
            scale: None,
            transform: None,
            vrr: None,
            bitdepth: None,
        };
        assert!(RefreshAdvisor::apply_command_args(RefreshBackend::Kde, &bad_kde_plan).is_empty());

        let bad_out_plan = RefreshPlan {
            output: "eDP-1.disable".to_string(),
            current_mode: "1".to_string(),
            target_mode: "2".to_string(),
            width: 1920,
            height: 1080,
            current_hz: 120.0,
            target_hz: 60.0,
            x: None,
            y: None,
            scale: None,
            transform: None,
            vrr: None,
            bitdepth: None,
        };
        assert!(RefreshAdvisor::apply_command_args(RefreshBackend::Kde, &bad_out_plan).is_empty());
        assert!(
            RefreshAdvisor::apply_command_args(RefreshBackend::Hyprland, &bad_out_plan).is_empty()
        );
    }

    #[test]
    fn detects_hyprland_and_kde_from_session_env_fallbacks() {
        assert_eq!(
            RefreshBackend::detect_from_values(Some("Hyprland"), None, None),
            RefreshBackend::Hyprland
        );
        assert_eq!(
            RefreshBackend::detect_from_values(Some("KDE"), None, None),
            RefreshBackend::Kde
        );
        assert_eq!(
            RefreshBackend::detect_from_values(None, Some("abc123_1700000"), None),
            RefreshBackend::Hyprland
        );
        assert_eq!(
            RefreshBackend::detect_from_values(Some(""), Some("abc123"), None),
            RefreshBackend::Hyprland
        );
        assert_eq!(
            RefreshBackend::detect_from_values(Some("   "), None, Some("6")),
            RefreshBackend::Kde
        );
        assert_eq!(
            RefreshBackend::detect_from_values(None, None, Some("6")),
            RefreshBackend::Kde
        );
        // Non-empty XDG_CURRENT_DESKTOP must not fall back to stale HYPRLAND/KDE env vars
        assert_eq!(
            RefreshBackend::detect_from_values(Some("GNOME"), None, Some("6")),
            RefreshBackend::Unsupported
        );
        assert_eq!(
            RefreshBackend::detect_from_values(Some("GNOME"), Some("abc123"), None),
            RefreshBackend::Unsupported
        );
        assert_eq!(
            RefreshBackend::detect_from_values(None, Some("   "), Some("  ")),
            RefreshBackend::Unsupported
        );
        assert_eq!(
            RefreshBackend::detect_from_values(None, None, None),
            RefreshBackend::Unsupported
        );
    }

    #[test]
    fn applied_rejects_truncating_dimensions_and_invalid_refresh_rates() {
        let base_plan = RefreshPlan {
            output: "eDP-1".to_string(),
            current_mode: "240hz".to_string(),
            target_mode: "60hz".to_string(),
            width: 2560,
            height: 1600,
            current_hz: 240.0,
            target_hz: 60.0,
            x: None,
            y: None,
            scale: None,
            transform: None,
            vrr: None,
            bitdepth: None,
        };
        let cfg_with_mode = |mode: Value| {
            json!({
                "outputs": [{
                    "name": "eDP-1",
                    "connected": true,
                    "enabled": true,
                    "currentModeId": "60hz",
                    "modes": [mode]
                }]
            })
        };

        // Sanity check: valid matching mode returns true
        let valid_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 60.0,
            "size": { "width": 2560, "height": 1600 }
        }));
        assert!(RefreshAdvisor::applied(&valid_cfg, &base_plan));

        // 64-bit width that would truncate to 2560 via `as i32` must be rejected
        let truncating_width_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 60.0,
            "size": { "width": (1i64 << 32) + 2560, "height": 1600 }
        }));
        assert!(!RefreshAdvisor::applied(&truncating_width_cfg, &base_plan));

        // 64-bit height that would truncate to 1600 via `as i32` must be rejected
        let truncating_height_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 60.0,
            "size": { "width": 2560, "height": (1i64 << 32) + 1600 }
        }));
        assert!(!RefreshAdvisor::applied(&truncating_height_cfg, &base_plan));

        // Non-positive or missing mode dimensions must be rejected
        let zero_dim_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 60.0,
            "size": { "width": 0, "height": 1600 }
        }));
        assert!(!RefreshAdvisor::applied(&zero_dim_cfg, &base_plan));

        let neg_dim_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 60.0,
            "size": { "width": 2560, "height": -1600 }
        }));
        assert!(!RefreshAdvisor::applied(&neg_dim_cfg, &base_plan));

        let missing_dim_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 60.0,
            "size": { "width": 2560 }
        }));
        assert!(!RefreshAdvisor::applied(&missing_dim_cfg, &base_plan));

        // Missing or non-positive mode refreshRate must be rejected
        let missing_hz_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "size": { "width": 2560, "height": 1600 }
        }));
        assert!(!RefreshAdvisor::applied(&missing_hz_cfg, &base_plan));

        let zero_hz_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": 0.0,
            "size": { "width": 2560, "height": 1600 }
        }));
        assert!(!RefreshAdvisor::applied(&zero_hz_cfg, &base_plan));

        let neg_hz_cfg = cfg_with_mode(json!({
            "id": "60hz",
            "refreshRate": -60.0,
            "size": { "width": 2560, "height": 1600 }
        }));
        assert!(!RefreshAdvisor::applied(&neg_hz_cfg, &base_plan));

        // Non-positive dimensions or non-positive/non-finite target_hz on plan must be rejected
        let mut zero_plan = base_plan.clone();
        zero_plan.width = 0;
        assert!(!RefreshAdvisor::applied(&zero_dim_cfg, &zero_plan));

        let mut neg_plan_h = base_plan.clone();
        neg_plan_h.height = -1600;
        assert!(!RefreshAdvisor::applied(&neg_dim_cfg, &neg_plan_h));

        let mut zero_plan_hz = base_plan.clone();
        zero_plan_hz.target_hz = 0.0;
        assert!(!RefreshAdvisor::applied(&zero_hz_cfg, &zero_plan_hz));

        let mut nan_plan_hz = base_plan.clone();
        nan_plan_hz.target_hz = f64::NAN;
        assert!(!RefreshAdvisor::applied(&valid_cfg, &nan_plan_hz));

        let mut inf_plan_hz = base_plan;
        inf_plan_hz.target_hz = f64::INFINITY;
        assert!(!RefreshAdvisor::applied(&valid_cfg, &inf_plan_hz));
    }

    #[test]
    fn hyprland_lua_eval_args_and_candidate_order() {
        let plan = RefreshPlan {
            output: "eDP-2".to_string(),
            target_mode: "2560x1600@60.00".to_string(),
            width: 2560,
            height: 1600,
            target_hz: 60.0,
            x: Some(0),
            y: Some(0),
            scale: Some(1.6),
            transform: Some(1),
            current_mode: "2560x1600@240.00".to_string(),
            current_hz: 240.0,
            vrr: None,
            bitdepth: None,
        };

        let lua = RefreshAdvisor::hyprland_lua_eval_args(&plan);
        assert_eq!(
            lua,
            vec![
                "eval",
                r#"hl.monitor({ output = "eDP-2", mode = "2560x1600@60.00", position = "0x0", scale = 1.6, transform = 1 })"#
            ]
        );

        let lua_first = RefreshAdvisor::apply_command_candidates_for_config(
            RefreshBackend::Hyprland,
            &plan,
            true,
        );
        assert_eq!(lua_first.len(), 2);
        assert_eq!(lua_first[0][0], "eval");
        assert_eq!(lua_first[1][0], "keyword");

        let legacy_first = RefreshAdvisor::apply_command_candidates_for_config(
            RefreshBackend::Hyprland,
            &plan,
            false,
        );
        assert_eq!(legacy_first.len(), 2);
        assert_eq!(legacy_first[0][0], "keyword");
        assert_eq!(legacy_first[1][0], "eval");

        // Rejects unsafe output names to prevent Lua injection.
        let mut bad_plan = plan;
        bad_plan.output = r#"eDP-2"); os.execute("id"#.to_string();
        assert!(RefreshAdvisor::hyprland_lua_eval_args(&bad_plan).is_empty());
    }
}
