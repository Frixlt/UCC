// SPDX-License-Identifier: GPL-3.0-or-later

//! Streaming `dbus-monitor` parser for external `org.freedesktop.Notifications.Notify` calls.
//! Filters self-emitted UCC alerts (`app_name` / sender) and discards body/summary immediately.

use std::time::{Duration, Instant};

const MAX_LINE_BYTES: usize = 4096;
const DEBOUNCE_WINDOW: Duration = Duration::from_millis(100);
const SELF_APP_NAMES: [&str; 4] = [
    "ucc-rusted",
    "UCC",
    "Frixit Control Center",
    "Uniwill Control Center",
];

pub struct NotificationMonitorParser {
    pending: Vec<u8>,
    dropping: bool,
    awaiting_app_name: bool,
    own_bus_name: Option<String>,
    last_emitted: Option<Instant>,
}

impl Default for NotificationMonitorParser {
    fn default() -> Self {
        Self::new(None)
    }
}

impl NotificationMonitorParser {
    pub fn new(own_bus_name: Option<String>) -> Self {
        Self {
            pending: Vec::with_capacity(256),
            dropping: false,
            awaiting_app_name: false,
            own_bus_name,
            last_emitted: None,
        }
    }

    pub fn set_own_bus_name(&mut self, own_bus_name: Option<String>) {
        self.own_bus_name = own_bus_name;
    }

    pub fn is_notify_header(line: &str) -> bool {
        let trimmed = line.trim();
        trimmed.starts_with("method call ")
            && trimmed.contains("interface=org.freedesktop.Notifications;")
            && trimmed.ends_with("member=Notify")
    }

    fn header_from_self(&self, line: &str) -> bool {
        let Some(ref own) = self.own_bus_name else {
            return false;
        };
        line.split_whitespace()
            .any(|tok| tok.strip_prefix("sender=") == Some(own.as_str()))
    }

    fn parse_string_arg(line: &str) -> Option<&str> {
        let trimmed = line.trim();
        let rest = trimmed.strip_prefix("string \"")?;
        rest.strip_suffix('"')
    }

    fn try_emit(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_emitted {
            if now.duration_since(prev) < DEBOUNCE_WINDOW {
                return false;
            }
        }
        self.last_emitted = Some(now);
        true
    }

    fn process_line(&mut self, line_bytes: &[u8], now: Instant) -> usize {
        let Ok(line) = std::str::from_utf8(line_bytes) else {
            self.awaiting_app_name = false;
            return 0;
        };
        if self.awaiting_app_name {
            self.awaiting_app_name = false;
            if let Some(app_name) = Self::parse_string_arg(line) {
                if !SELF_APP_NAMES.contains(&app_name) && self.try_emit(now) {
                    return 1;
                }
            } else if Self::is_notify_header(line) {
                // Back-to-back Notify header without visible string line
                if self.header_from_self(line) {
                    return 0;
                }
                let emitted = usize::from(self.try_emit(now));
                self.awaiting_app_name = true;
                return emitted;
            } else if self.try_emit(now) {
                // Emit conservatively if dbus-monitor omitted arg details
                return 1;
            }
        } else if Self::is_notify_header(line) && !self.header_from_self(line) {
            self.awaiting_app_name = true;
        }
        0
    }

    /// Feeds raw stdout bytes from `dbus-monitor` and returns the count of external Notify events triggered.
    pub fn feed_bytes(&mut self, bytes: &[u8], now: Instant) -> usize {
        let mut count = 0usize;
        let mut rest = bytes;

        while !rest.is_empty() {
            if self.dropping {
                if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                    self.dropping = false;
                    self.awaiting_app_name = false;
                    rest = &rest[nl + 1..];
                } else {
                    break;
                }
                continue;
            }

            if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
                let seg = &rest[..nl];
                rest = &rest[nl + 1..];
                if self.pending.is_empty() {
                    if seg.len() <= MAX_LINE_BYTES {
                        count += self.process_line(seg, now);
                    } else {
                        self.awaiting_app_name = false;
                    }
                } else if self.pending.len().saturating_add(seg.len()) <= MAX_LINE_BYTES {
                    let mut pending = std::mem::take(&mut self.pending);
                    pending.extend_from_slice(seg);
                    count += self.process_line(&pending, now);
                    pending.clear();
                    self.pending = pending;
                } else {
                    self.pending.clear();
                    self.awaiting_app_name = false;
                }
            } else {
                if self.pending.len().saturating_add(rest.len()) <= MAX_LINE_BYTES {
                    self.pending.extend_from_slice(rest);
                } else {
                    self.pending.clear();
                    self.dropping = true;
                    self.awaiting_app_name = false;
                }
                break;
            }
        }

        count
    }

    /// Clears buffered partial line and parser state (e.g., before respawning dbus-monitor).
    pub fn reset(&mut self) {
        self.pending.clear();
        self.dropping = false;
        self.awaiting_app_name = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_self_notifications_and_debounces_external_ones() {
        let mut parser = NotificationMonitorParser::new(Some(":1.77".to_string()));
        let t0 = Instant::now();

        let self_app = b"method call time=1.0 sender=:1.42 -> destination=:1.5 serial=9 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"ucc-rusted\"\n   uint32 0\n";
        assert_eq!(parser.feed_bytes(self_app, t0), 0);

        let legacy_app = b"method call time=1.05 sender=:1.42 -> destination=:1.5 serial=9 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Frixit Control Center\"\n   uint32 0\n";
        assert_eq!(
            parser.feed_bytes(legacy_app, t0 + Duration::from_millis(50)),
            0
        );

        let self_sender = b"method call time=1.1 sender=:1.77 -> destination=:1.5 serial=10 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Other\"\n";
        assert_eq!(
            parser.feed_bytes(self_sender, t0 + Duration::from_millis(200)),
            0
        );

        let external = b"method call time=1.2 sender=:1.88 -> destination=:1.5 serial=11 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Firefox\"\n";
        assert_eq!(
            parser.feed_bytes(external, t0 + Duration::from_millis(400)),
            1
        );
        // Within 100ms debounce -> suppressed
        assert_eq!(
            parser.feed_bytes(external, t0 + Duration::from_millis(450)),
            0
        );
        // After 100ms -> allowed again
        assert_eq!(
            parser.feed_bytes(external, t0 + Duration::from_millis(550)),
            1
        );
    }

    #[test]
    fn truncating_oversized_line_resets_awaiting_app_name() {
        let mut parser = NotificationMonitorParser::new(None);
        let t0 = Instant::now();

        let header = b"method call time=1.0 sender=:1.88 -> destination=:1.5 serial=1 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n";
        assert_eq!(parser.feed_bytes(header, t0), 0);

        // Oversized line exceeding MAX_LINE_BYTES (4096) followed by a non-app_name line
        let mut oversized = Vec::with_capacity(MAX_LINE_BYTES + 128);
        oversized.extend_from_slice(b"   string \"");
        oversized.extend(std::iter::repeat_n(b'a', MAX_LINE_BYTES + 32));
        oversized.extend_from_slice(b"\"\n   uint32 0\n");

        // Must NOT emit a bogus notification on `uint32 0` because awaiting_app_name was cleared.
        assert_eq!(
            parser.feed_bytes(&oversized, t0 + Duration::from_millis(200)),
            0
        );

        // Subsequent well-formed external notification still works normally.
        let external = b"method call time=2.0 sender=:1.88 -> destination=:1.5 serial=2 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Signal\"\n";
        assert_eq!(
            parser.feed_bytes(external, t0 + Duration::from_millis(500)),
            1
        );
    }

    #[test]
    fn invalid_utf8_line_clears_awaiting_app_name() {
        let mut parser = NotificationMonitorParser::new(None);
        let t0 = Instant::now();
        let header = b"method call time=1.0 sender=:1.88 -> destination=:1.5 serial=1 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n";
        assert_eq!(parser.feed_bytes(header, t0), 0);
        // Invalid UTF-8 where app_name line would be must clear awaiting_app_name
        assert_eq!(parser.feed_bytes(&[0xff, 0xfe, b'\n'], t0), 0);
        // Subsequent unrelated string line must NOT trigger a spurious emit
        assert_eq!(
            parser.feed_bytes(
                b"   string \"unrelated\"\n",
                t0 + Duration::from_millis(200)
            ),
            0
        );
    }

    #[test]
    fn set_own_bus_name_updates_self_sender_filter() {
        let mut parser = NotificationMonitorParser::new(Some(":1.77".to_string()));
        let t0 = Instant::now();

        let from_old = b"method call time=1.0 sender=:1.77 -> destination=:1.5 serial=1 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Other\"\n";
        let from_new = b"method call time=1.1 sender=:1.99 -> destination=:1.5 serial=2 path=/org/freedesktop/Notifications; interface=org.freedesktop.Notifications; member=Notify\n   string \"Other\"\n";

        assert_eq!(parser.feed_bytes(from_old, t0), 0);
        assert_eq!(
            parser.feed_bytes(from_new, t0 + Duration::from_millis(200)),
            1
        );

        // After session bus reconnect with new unique_name, filter switches to :1.99
        parser.set_own_bus_name(Some(":1.99".to_string()));
        assert_eq!(
            parser.feed_bytes(from_new, t0 + Duration::from_millis(400)),
            0
        );
        assert_eq!(
            parser.feed_bytes(from_old, t0 + Duration::from_millis(600)),
            1
        );
    }
}
