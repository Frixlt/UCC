// SPDX-License-Identifier: GPL-3.0-or-later

//! Lid-switch internal panel DPMS controller using standard Hyprland/KDE commands.

use crate::refresh_advisor::{is_internal_panel, valid_output_name, RefreshBackend};
use serde_json::{Map, Value};

pub struct LidDisplayHandler {
    backend: RefreshBackend,
    source: &'static str,
    lid_config: Map<String, Value>,
    profile_lid_action: Option<String>,
    lid_closed: bool,
    initialized: bool,
    started_with_lid_closed: bool,
    disabled_monitors: Vec<String>,
}

impl LidDisplayHandler {
    pub fn new(backend: RefreshBackend) -> Self {
        Self {
            backend,
            source: "ac",
            lid_config: Map::new(),
            profile_lid_action: None,
            lid_closed: false,
            initialized: false,
            started_with_lid_closed: false,
            disabled_monitors: Vec::new(),
        }
    }

    pub fn policy_value_changed(&mut self, val: &Value) {
        if let Some(src) = val.get("real_power_source").and_then(|v| v.as_str()) {
            match src {
                "ac" => self.source = "ac",
                "type_c" => self.source = "type_c",
                "bat" => self.source = "bat",
                _ => {}
            }
        }
    }

    pub fn device_settings_changed(&mut self, json: &str) {
        match serde_json::from_str::<Value>(json) {
            Ok(val) => {
                self.lid_config = val
                    .get("lid")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to parse device settings JSON in lid handler");
            }
        }
    }

    fn normalize_lid_action(raw: &str) -> Option<&'static str> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "screen_off" => Some("screen_off"),
            "ignore" => Some("ignore"),
            "suspend" => Some("suspend"),
            "hibernate" => Some("hibernate"),
            "poweroff" => Some("poweroff"),
            "lock" => Some("lock"),
            _ => None,
        }
    }

    pub fn active_profile_changed(&mut self, json: &str) {
        match serde_json::from_str::<Value>(json) {
            Ok(val) => {
                self.profile_lid_action = val
                    .get("display")
                    .and_then(|d| d.get("lidCloseAction"))
                    .and_then(|v| v.as_str())
                    .and_then(Self::normalize_lid_action)
                    .map(str::to_string);
            }
            Err(err) => {
                tracing::warn!(error = %err, "Failed to parse active profile JSON in lid handler");
            }
        }
    }

    fn action_for_source_str(&self, source: &str) -> &str {
        if let Some(ref action) = self.profile_lid_action {
            return action.as_str();
        }
        if let Some(s) = self
            .lid_config
            .get(source)
            .and_then(|v| v.as_str())
            .and_then(Self::normalize_lid_action)
        {
            return s;
        }
        if source == "bat" {
            "suspend"
        } else {
            "ignore"
        }
    }

    pub fn is_lid_closed(&self) -> bool {
        self.lid_closed
    }

    /// Processes a lid state transition and returns `(program, args)` commands to execute.
    pub fn on_lid_state_changed(
        &mut self,
        closed: bool,
        internal_monitors: &[String],
    ) -> Vec<(&'static str, Vec<String>)> {
        if !self.initialized {
            self.initialized = true;
            self.lid_closed = closed;
            self.started_with_lid_closed = closed;
            return Vec::new();
        }
        if closed == self.lid_closed {
            return Vec::new();
        }
        self.lid_closed = closed;

        if self.backend == RefreshBackend::Unsupported {
            self.started_with_lid_closed = false;
            self.disabled_monitors.clear();
            return Vec::new();
        }

        let backend = self.backend;
        let build_cmd = |mon: &str, enable: bool| -> Option<(&'static str, Vec<String>)> {
            match backend {
                RefreshBackend::Hyprland => {
                    let dpms = if enable { "on" } else { "off" };
                    Some((
                        "hyprctl",
                        vec![
                            "dispatch".to_string(),
                            "dpms".to_string(),
                            dpms.to_string(),
                            mon.to_string(),
                        ],
                    ))
                }
                RefreshBackend::Kde => {
                    let state = if enable { "enable" } else { "disable" };
                    Some(("kscreen-doctor", vec![format!("output.{mon}.{state}")]))
                }
                RefreshBackend::Unsupported => None,
            }
        };

        if closed {
            self.started_with_lid_closed = false;
            let act = self.action_for_source_str(self.source);
            if act != "screen_off" {
                self.disabled_monitors.clear();
                return Vec::new();
            }
            self.disabled_monitors.clear();
            self.disabled_monitors.extend(
                internal_monitors
                    .iter()
                    .filter(|mon| is_internal_panel(mon) && valid_output_name(mon))
                    .cloned(),
            );
            self.disabled_monitors
                .iter()
                .filter_map(|mon| build_cmd(mon, false))
                .collect()
        } else {
            let was_started_closed = std::mem::take(&mut self.started_with_lid_closed);
            let act = self.action_for_source_str(self.source);
            if !was_started_closed && self.disabled_monitors.is_empty() && act != "screen_off" {
                return Vec::new();
            }
            let mut targets = std::mem::take(&mut self.disabled_monitors);
            for mon in internal_monitors
                .iter()
                .filter(|mon| is_internal_panel(mon) && valid_output_name(mon))
            {
                if !targets.iter().any(|existing| existing == mon) {
                    targets.push(mon.clone());
                }
            }
            targets
                .into_iter()
                .filter_map(|mon| build_cmd(&mon, true))
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_standard_hyprctl_dispatch_dpms_on_close_and_open() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
        let monitors = vec!["eDP-1".to_string(), "HDMI-A-1".to_string()];

        // Initial seed produces no commands
        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());

        let close_cmds = handler.on_lid_state_changed(true, &monitors);
        assert_eq!(close_cmds.len(), 1);
        assert_eq!(close_cmds[0].0, "hyprctl");
        assert_eq!(close_cmds[0].1, vec!["dispatch", "dpms", "off", "eDP-1"]);

        let open_cmds = handler.on_lid_state_changed(false, &monitors);
        assert_eq!(open_cmds.len(), 1);
        assert_eq!(open_cmds[0].1, vec!["dispatch", "dpms", "on", "eDP-1"]);
    }

    #[test]
    fn reopen_falls_back_to_cached_disabled_monitors_when_current_is_empty() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Kde);
        handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
        let monitors = vec!["eDP-1".to_string()];

        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());

        let close_cmds = handler.on_lid_state_changed(true, &monitors);
        assert_eq!(
            close_cmds,
            vec![("kscreen-doctor", vec!["output.eDP-1.disable".to_string()])]
        );

        // Compositor omits the disabled panel on reopen -> must still re-enable cached monitor.
        let open_cmds = handler.on_lid_state_changed(false, &[]);
        assert_eq!(
            open_cmds,
            vec![("kscreen-doctor", vec!["output.eDP-1.enable".to_string()])]
        );

        // Cache was cleared; a subsequent close with empty monitors and reopen does nothing.
        assert!(handler.on_lid_state_changed(true, &[]).is_empty());
        assert!(handler.on_lid_state_changed(false, &[]).is_empty());
    }

    #[test]
    fn reopen_reenables_union_of_cached_and_reported_internal_panels() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
        let both = ["eDP-1".to_string(), "DSI-1".to_string()];
        assert!(handler.on_lid_state_changed(false, &both).is_empty());
        let close_cmds = handler.on_lid_state_changed(true, &both);
        assert_eq!(close_cmds.len(), 2);

        // Compositor omits disabled DSI-1 on reopen while still reporting eDP-1.
        let open_cmds = handler.on_lid_state_changed(false, &["eDP-1".to_string()]);
        assert_eq!(
            open_cmds,
            vec![
                (
                    "hyprctl",
                    vec![
                        "dispatch".into(),
                        "dpms".into(),
                        "on".into(),
                        "eDP-1".into()
                    ]
                ),
                (
                    "hyprctl",
                    vec![
                        "dispatch".into(),
                        "dpms".into(),
                        "on".into(),
                        "DSI-1".into()
                    ]
                ),
            ]
        );
    }

    #[test]
    fn reopen_does_not_enable_panel_when_close_action_was_ignore() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        handler.device_settings_changed(r#"{"lid":{"ac":"ignore"}}"#);
        let monitors = vec!["eDP-1".to_string()];

        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
        assert!(handler.on_lid_state_changed(true, &monitors).is_empty());
        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
    }

    #[test]
    fn rejects_invalid_output_names_for_kscreen_injection_safety() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Kde);
        handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
        let bad = vec![
            "eDP-1.enable".to_string(),
            "eDP-1:foo".to_string(),
            "eDP-1@60".to_string(),
            "-eDP-1".to_string(),
            "eDP-1".to_string(),
        ];

        assert!(handler.on_lid_state_changed(false, &bad).is_empty());
        let close_cmds = handler.on_lid_state_changed(true, &bad);
        assert_eq!(
            close_cmds,
            vec![("kscreen-doctor", vec!["output.eDP-1.disable".to_string()])]
        );
    }

    #[test]
    fn unconfigured_ac_and_type_c_default_to_ignore() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        let monitors = vec!["eDP-1".to_string()];
        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
        assert!(handler.on_lid_state_changed(true, &monitors).is_empty());
        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());

        handler.policy_value_changed(&serde_json::json!({"real_power_source": "type_c"}));
        assert!(handler.on_lid_state_changed(true, &monitors).is_empty());
    }

    #[test]
    fn profile_lid_close_action_overrides_power_device_settings() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        let monitors = vec!["eDP-1".to_string()];
        handler.device_settings_changed(r#"{"lid":{"ac":"ignore"}}"#);
        handler.active_profile_changed(r#"{"display":{"lidCloseAction":"screen_off"}}"#);

        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
        let close_cmds = handler.on_lid_state_changed(true, &monitors);
        assert_eq!(close_cmds.len(), 1);
        assert_eq!(close_cmds[0].1, vec!["dispatch", "dpms", "off", "eDP-1"]);
        let open_cmds = handler.on_lid_state_changed(false, &monitors);
        assert_eq!(open_cmds.len(), 1);

        handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
        handler.active_profile_changed(r#"{"display":{"lidCloseAction":"ignore"}}"#);
        assert!(handler.on_lid_state_changed(true, &monitors).is_empty());
    }

    #[test]
    fn normalizes_and_validates_lid_actions_with_fallback() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        let monitors = vec!["eDP-1".to_string()];

        // Whitespace and mixed-case lid_config action is normalized.
        handler.device_settings_changed(r#"{"lid":{"ac":"  SCREEN_OFF  "}}"#);
        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
        let close_cmds = handler.on_lid_state_changed(true, &monitors);
        assert_eq!(close_cmds.len(), 1);
        assert_eq!(close_cmds[0].1, vec!["dispatch", "dpms", "off", "eDP-1"]);
        let _ = handler.on_lid_state_changed(false, &monitors);

        // Invalid profile lidCloseAction is ignored and falls back to lid_config.
        handler.active_profile_changed(r#"{"display":{"lidCloseAction":"invalid_action"}}"#);
        let close_cmds2 = handler.on_lid_state_changed(true, &monitors);
        assert_eq!(close_cmds2.len(), 1);
        let _ = handler.on_lid_state_changed(false, &monitors);

        // Invalid lid_config action falls back to default ("ignore" on AC).
        handler.device_settings_changed(r#"{"lid":{"ac":"bogus"}}"#);
        assert!(handler.on_lid_state_changed(true, &monitors).is_empty());
    }

    #[test]
    fn lock_action_does_not_turn_dpms_off_or_on() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        let monitors = vec!["eDP-1".to_string()];
        handler.device_settings_changed(r#"{"lid":{"ac":"lock"}}"#);

        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
        assert!(handler.on_lid_state_changed(true, &monitors).is_empty());
        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
    }

    #[test]
    fn malformed_json_preserves_previous_lid_configuration() {
        let mut handler = LidDisplayHandler::new(RefreshBackend::Hyprland);
        let monitors = vec!["eDP-1".to_string()];
        handler.device_settings_changed(r#"{"lid":{"ac":"screen_off"}}"#);
        handler.device_settings_changed("{not valid json");
        handler.active_profile_changed("{also invalid");

        assert!(handler.on_lid_state_changed(false, &monitors).is_empty());
        let close_cmds = handler.on_lid_state_changed(true, &monitors);
        assert_eq!(close_cmds.len(), 1);
        assert_eq!(close_cmds[0].1, vec!["dispatch", "dpms", "off", "eDP-1"]);
    }
}
