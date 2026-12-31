// SPDX-License-Identifier: GPL-3.0-or-later
mod cooling;
mod ec_controls;
mod io;
mod navigation;
mod peripherals;
mod power_dgpu;
mod profiles;
mod profiles_extra;

use crate::{
    ipc::{Call, Route},
    model::Vm,
};
use serde_json::Value;
use ucc_i18n::Message::Invalid;

pub(super) enum Dispatch {
    /// Command handled; apply pending `route` change if it differs from `vm.route`.
    Handled,
    /// Command handled and already finalized routing (early `return Some(())`).
    Done,
    /// Command belongs to this domain but validation or execution failed (`return None`).
    Invalid,
    /// Command key does not belong to this domain.
    Skip,
}

pub(super) fn next<'a>(opts: &[&'a str], current: &Value) -> Option<&'a str> {
    if opts.is_empty() {
        return None;
    }
    let i = opts
        .iter()
        .position(|v| current == *v)
        .map_or(0, |i| (i + 1) % opts.len());
    Some(opts[i])
}

impl Vm {
    // A telemetry poll can be in flight when the pointer is released.
    // Keep only the last committed speed and recheck manual mode on reply.
    pub fn take_water_request(&mut self) -> Option<Call> {
        if self.pending {
            return None;
        }
        let speed = self.queued_water_speed.take()?;
        if self.route != Route(2, 2)
            || !self.online
            || self.get("IsWaterCoolerAutoControlEnabled") != false
            || self.get("GetWaterCoolerFanSpeed") == speed
        {
            return None;
        }
        self.pending_water_speed = Some(speed);
        Some(Call::Int("SetWaterCoolerFanSpeed", "speed", speed))
    }

    pub fn command(&mut self, cmd: &str) -> Option<Call> {
        if cmd == "lab" || cmd.starts_with("lab:") || cmd.starts_with("lab-") {
            let (op, arg) = cmd.split_once(':').unwrap_or((cmd, ""));
            self.lab.command(op, arg, self.route, self.pref.english);
            return None;
        }
        self.curve_drag = None;
        if self.confirm_removal.is_some() && !matches!(cmd, "cancel" | "confirm") {
            self.confirm_removal = None;
        }
        if self.curve_prompt.is_some()
            && !matches!(
                cmd,
                "cancel" | "curve-prompt-confirm" | "curve-prompt-cancel"
            )
        {
            self.curve_prompt = None;
        }
        if cmd != "undo-home" {
            self.undo_home = None;
        }
        if !matches!(cmd, "undo-removal" | "confirm") {
            self.undo_removal = None;
        }
        self.message = None;
        let mut call = None;
        let revision = self.draft.revision;
        if self.try_command(cmd, &mut call).is_none() && self.message.is_none() {
            self.message = Some(Invalid)
        }
        if self.draft.revision != revision {
            crate::changes::reconcile(self);
        }
        call
    }

    fn try_command(&mut self, cmd: &str, call: &mut Option<Call>) -> Option<()> {
        let (k, arg) = cmd.split_once(':').unwrap_or((cmd, ""));
        let mut route = self.route;
        let handlers = [
            navigation::handle,
            profiles::handle,
            cooling::handle,
            power_dgpu::handle,
            peripherals::handle,
            ec_controls::handle,
        ];
        for handler in handlers {
            match handler(self, cmd, k, arg, call, &mut route) {
                Dispatch::Handled => {
                    if route != self.route {
                        self.change(route);
                    }
                    return Some(());
                }
                Dispatch::Done => return Some(()),
                Dispatch::Invalid => return None,
                Dispatch::Skip => {}
            }
        }
        None
    }
}
