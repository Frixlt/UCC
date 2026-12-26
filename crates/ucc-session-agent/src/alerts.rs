// SPDX-License-Identifier: GPL-3.0-or-later

//! Stateful decision logic for driver health and power-source notifications.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverAlertAction {
    None,
    Close(u32),
    Notify(String),
    Replace { close_id: u32, problem: String },
}

#[derive(Debug, Default, Clone)]
pub struct DriverAlertState {
    current_problem: String,
    notified: bool,
    generation: u64,
    active_id: u32,
    pending: bool,
}

impl DriverAlertState {
    /// Clears cached notification tracking after the desktop notification daemon restarts
    /// so stale notification IDs are never closed against the new daemon instance.
    pub fn reset_notifications(&mut self) {
        self.notified = false;
        self.active_id = 0;
        self.pending = false;
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn evaluate(&mut self, status: &Value) -> (u64, DriverAlertAction) {
        let healthy = status
            .get("healthy")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let problem = if healthy {
            ""
        } else {
            status
                .get("message")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Kernel driver unavailable")
        };

        let mut close_id = None;
        if problem != self.current_problem {
            self.current_problem.clear();
            self.current_problem.push_str(problem);
            self.notified = false;
            self.generation = self.generation.wrapping_add(1);
            self.pending = false;
            if self.active_id != 0 {
                close_id = Some(self.active_id);
                self.active_id = 0;
            }
        }

        if problem.is_empty() || self.pending || self.notified {
            let act = match close_id {
                Some(id) => DriverAlertAction::Close(id),
                None => DriverAlertAction::None,
            };
            return (self.generation, act);
        }

        self.pending = true;
        let problem_owned = problem.to_string();
        let act = match close_id {
            Some(id) => DriverAlertAction::Replace {
                close_id: id,
                problem: problem_owned,
            },
            None => DriverAlertAction::Notify(problem_owned),
        };
        (self.generation, act)
    }

    pub fn on_notify_finished(
        &mut self,
        generation: u64,
        notification_id: Option<u32>,
    ) -> Option<u32> {
        if generation != self.generation {
            return notification_id;
        }
        self.pending = false;
        if let Some(id) = notification_id {
            self.active_id = id;
            self.notified = true;
        }
        None
    }

    pub fn on_notification_closed(&mut self, id: u32) {
        if id != 0 && self.active_id == id {
            self.active_id = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerSourceNotice {
    pub icon: &'static str,
    pub title: &'static str,
    pub body: &'static str,
}

#[derive(Debug, Default, Clone)]
pub struct PowerSourceAlertState {
    source: &'static str,
    announced: &'static str,
}

impl PowerSourceAlertState {
    pub fn reset(&mut self) {
        self.source = "";
        self.announced = "";
    }

    /// Returns `true` if the transition should schedule the debounce timer.
    pub fn on_policy_value(&mut self, val: &Value) -> bool {
        let src = val
            .get("effective_source")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                val.get("real_power_source")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                val.get("current_mode")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            });
        let Some(src) = src else {
            return false;
        };
        let normalized = match src {
            "ac" => "ac",
            "bat" => "bat",
            "type_c" => "type_c",
            _ => return false,
        };
        if self.source.is_empty() {
            self.source = normalized;
            self.announced = normalized;
            return false;
        }
        if self.source == normalized {
            return false;
        }
        self.source = normalized;
        true
    }

    /// Returns `true` if the transition should schedule the debounce timer.
    pub fn on_policy_json(&mut self, json: &str) -> bool {
        let Ok(val) = serde_json::from_str::<Value>(json) else {
            return false;
        };
        self.on_policy_value(&val)
    }

    pub fn has_pending_notice(&self, read_only_preview: bool) -> bool {
        !read_only_preview && self.source != self.announced && !self.source.is_empty()
    }

    pub fn take_pending_notice(&mut self, read_only_preview: bool) -> Option<PowerSourceNotice> {
        if !self.has_pending_notice(read_only_preview) {
            return None;
        }
        self.announced = self.source;
        Some(match self.source {
            "bat" => PowerSourceNotice {
                icon: "battery",
                title: "Battery power",
                body: "Running on battery power.",
            },
            "type_c" => PowerSourceNotice {
                icon: "ac-adapter",
                title: "USB-C power connected",
                body: "USB-C power is connected.",
            },
            _ => PowerSourceNotice {
                icon: "ac-adapter",
                title: "AC power connected",
                body: "AC power is connected.",
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn driver_alert_opens_and_closes_once_per_problem() {
        let mut st = DriverAlertState::default();
        let (g1, act1) = st.evaluate(&json!({"healthy": false, "message": "tuxedo_io missing"}));
        assert_eq!(act1, DriverAlertAction::Notify("tuxedo_io missing".into()));
        assert_eq!(st.on_notify_finished(g1, Some(42)), None);

        let (_, act2) = st.evaluate(&json!({"healthy": false, "message": "tuxedo_io missing"}));
        assert_eq!(act2, DriverAlertAction::None);

        let (_, act3) = st.evaluate(&json!({"healthy": true}));
        assert_eq!(act3, DriverAlertAction::Close(42));
    }

    #[test]
    fn driver_alert_reset_notifications_invalidates_stale_id_and_allows_renotify() {
        let mut st = DriverAlertState::default();
        let (g1, act1) = st.evaluate(&json!({"healthy": false, "message": "tuxedo_io missing"}));
        assert_eq!(act1, DriverAlertAction::Notify("tuxedo_io missing".into()));
        assert_eq!(st.on_notify_finished(g1, Some(42)), None);

        st.reset_notifications();
        let (_, act2) = st.evaluate(&json!({"healthy": false, "message": "tuxedo_io missing"}));
        assert_eq!(act2, DriverAlertAction::Notify("tuxedo_io missing".into()));
    }

    #[test]
    fn power_source_alert_skips_initial_state_and_emits_on_change() {
        let mut st = PowerSourceAlertState::default();
        assert!(!st.on_policy_json(r#"{"real_power_source":"ac"}"#));
        assert_eq!(st.take_pending_notice(false), None);

        assert!(st.on_policy_json(r#"{"real_power_source":"bat"}"#));
        let notice = st.take_pending_notice(false).unwrap();
        assert_eq!(notice.icon, "battery");
        assert_eq!(st.take_pending_notice(false), None);
    }
}
