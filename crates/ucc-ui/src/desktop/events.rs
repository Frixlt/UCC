// SPDX-License-Identifier: GPL-3.0-or-later
use super::{
    respawn::respawn_process,
    shortcuts::{curve_shortcut, reactive_key_label, shortcut},
    Desktop,
};
use crate::ipc::Route;
use i_slint_backend_winit::{
    winit::{
        event::{ElementState, WindowEvent},
        keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey},
        platform::modifier_supplement::KeyEventExtModifierSupplement,
    },
    EventResult,
};
use ucc_i18n::Message;
use ucc_ui::Shell;

impl Desktop {
    pub(super) fn on_event(&self, ui: &Shell, event: &WindowEvent) -> EventResult {
        match event {
            WindowEvent::Focused(on) => {
                self.power_stale.set(true);
                self.focused.set(*on);
                self.mods.set(ModifiersState::empty());
                self.vm.borrow_mut().ctrl_held = false;
                ui.set_ctrl_held(false);
                if *on {
                    self.request(true, None)
                } else {
                    self.poll.stop();
                    self.wave.stop()
                }
            }
            WindowEvent::Occluded(on) => {
                self.power_stale.set(true);
                self.covered.set(*on);
                if *on {
                    self.poll.stop();
                    self.wave.stop()
                } else {
                    self.request(true, None)
                }
            }
            WindowEvent::RedrawRequested => {
                if self.blur.get().is_none() {
                    self.paint(ui)
                }
                self.schedule(ui);
            }
            WindowEvent::ModifiersChanged(m) => {
                self.mods.set(m.state());
                let ctrl = m.state().control_key();
                self.vm.borrow_mut().ctrl_held = ctrl;
                ui.set_ctrl_held(ctrl);
            }
            WindowEvent::KeyboardInput { event: key, .. }
                if key.state == ElementState::Pressed && !key.repeat =>
            {
                let mut vm = self.vm.borrow_mut();
                if key.logical_key == Key::Named(NamedKey::Escape)
                    && vm.lab.open
                    && vm.search.is_none()
                    && vm.confirm_removal.is_none()
                    && !vm.changes_open
                {
                    drop(vm);
                    ui.invoke_action("lab".into());
                    return EventResult::PreventDefault;
                }
                if key.logical_key == Key::Named(NamedKey::Escape)
                    && (vm.recorder
                        || vm.search.is_some()
                        || vm.confirmation.is_some()
                        || vm.confirm_removal.is_some()
                        || vm.curve_prompt.is_some()
                        || vm.changes_open)
                {
                    let action = if vm.search.is_some() {
                        "search"
                    } else if vm.recorder {
                        "record"
                    } else {
                        "cancel"
                    };
                    drop(vm);
                    ui.invoke_action(action.into());
                    return EventResult::PreventDefault;
                }
                let logical = key.key_without_modifiers();
                if vm.search.is_some() {
                    let step = match key.logical_key {
                        Key::Named(NamedKey::ArrowUp) => Some("search-step:up"),
                        Key::Named(NamedKey::ArrowDown) => Some("search-step:down"),
                        Key::Named(NamedKey::Enter) => Some("first"),
                        _ => None,
                    };
                    if let Some(cmd) = step {
                        drop(vm);
                        ui.invoke_action(cmd.into());
                        return EventResult::PreventDefault;
                    }
                }
                if !vm.lab.open
                    && vm.route == Route(4, 0)
                    && vm.search.is_none()
                    && vm.draft.scenes[0].reactive()
                    && self.mods.get().is_empty()
                {
                    let label = reactive_key_label(key.physical_key);
                    if let Some((_, _, x, y, w, h)) = crate::keyboard::geometry(&vm)
                        .into_iter()
                        .find(|r| r.0 == label)
                    {
                        vm.draft.scenes[0].tap(x + w / 2., y + h / 2.);
                        drop(vm);
                        self.paint(ui);
                        vm = self.vm.borrow_mut();
                    }
                }
                if !vm.lab.open
                    && matches!(vm.route, Route(2, 0 | 2))
                    && vm.search.is_none()
                    && !vm.recorder
                {
                    if let Some(action) =
                        curve_shortcut(self.mods.get(), key.physical_key, &logical)
                    {
                        drop(vm);
                        ui.invoke_action(action.into());
                        return EventResult::PreventDefault;
                    }
                }
                if let Some(s) = shortcut(self.mods.get(), &logical) {
                    if vm.recorder {
                        vm.pref.shortcut = s;
                        vm.recorder = false;
                        if let Err(err) = vm.pref.save() {
                            eprintln!("ucc-ui: failed to save shortcut: {err}");
                            vm.failure = err.to_string().chars().take(100).collect();
                            vm.message = Some(Message::Failed);
                        }
                        drop(vm);
                        self.paint(ui);
                        return EventResult::PreventDefault;
                    }
                    let physical = matches!(
                        (key.physical_key, vm.pref.shortcut.as_str()),
                        (PhysicalKey::Code(KeyCode::Space), "Ctrl+Space")
                            | (PhysicalKey::Code(KeyCode::KeyK), "Ctrl+K")
                    );
                    if s == vm.pref.shortcut
                        || physical && self.mods.get() == ModifiersState::CONTROL
                    {
                        drop(vm);
                        ui.invoke_action("search".into());
                        return EventResult::PreventDefault;
                    }
                }
            }
            _ => {}
        }
        EventResult::Propagate
    }

    pub(super) fn act(&self, ui: &Shell, cmd: &str) {
        if cmd == "activate" {
            self.activate_window(ui);
            return;
        }
        if cmd == "source-changed" {
            self.wave.stop();
            self.power_stale.set(true);
            self.request(true, None);
            return;
        }
        if cmd == "poll" {
            self.request(false, None);
            return;
        }
        let mut vm = self.vm.borrow_mut();
        if cmd == "restart-ui" {
            if let Err(err) = vm.pref.save() {
                vm.failure = err.to_string().chars().take(100).collect();
                vm.message = Some(Message::Failed);
                drop(vm);
                self.paint(ui);
                return;
            }
            let mut snap = vm.snapshot_for_respawn();
            snap.scroll_y = Some(ui.get_scroll_y());
            match respawn_process(&snap) {
                Ok(_) => {
                    drop(vm);
                    let _ = slint::quit_event_loop();
                }
                Err(err) => {
                    vm.failure = err.to_string().chars().take(100).collect();
                    vm.message = Some(Message::Failed);
                    drop(vm);
                    self.paint(ui);
                }
            }
            return;
        }
        let old = vm.route;
        let search = vm.search.is_some();
        let local_removal = (cmd == "confirm"
            && vm.confirm_removal.as_ref().is_some_and(|r| r.builtin))
            || (cmd == "undo-removal" && vm.undo_removal.as_ref().is_some_and(|r| r.builtin));
        let write = vm.command(cmd);
        let navigate = old != vm.route
            || search != vm.search.is_some()
            || cmd == "language"
            || cmd == "about"
            || cmd == "back";
        if local_removal
            || matches!(
                cmd.split(':').next(),
                Some(
                    "nav"
                        | "home"
                        | "theme"
                        | "theme-toggle"
                        | "side"
                        | "window"
                        | "linked-side"
                        | "density"
                        | "tint"
                        | "blur"
                        | "motion"
                        | "motion-battery"
                        | "lang"
                        | "opaque"
                        | "layout"
                        | "fast"
                        | "interval"
                        | "import-qt"
                        | "default-key"
                        | "home-toggle"
                        | "home-move"
                        | "home-size"
                        | "home-reset"
                        | "undo-home"
                        | "renderer"
                        | "renderer-battery"
                        | "restore-builtin-profiles"
                        | "restore-builtin-fans"
                        | "restore-builtin-lights"
                        | "pin"
                        | "save-swatch"
                        | "remove-swatch"
                )
            )
        {
            if let Err(err) = vm.pref.save() {
                eprintln!("ucc-ui: failed to save preferences: {err}");
                vm.failure = err.to_string().chars().take(100).collect();
                vm.message = Some(Message::Failed);
            }
        }
        let open = vm.search.is_some();
        drop(vm);
        let reload_history =
            (cmd.starts_with("history:") || cmd == "pause") && !self.vm.borrow().paused;
        if write.is_some() || cmd == "refresh" || navigate && !open || reload_history {
            self.request(true, write)
        }
        self.paint(ui);
        if navigate
            || cmd == "lab"
            || cmd.starts_with("lab:")
            || cmd.starts_with("template:")
            || cmd.starts_with("fan-preview:")
        {
            ui.invoke_top();
            if open {
                ui.invoke_clear_search();
                ui.invoke_focus_search()
            }
        }
        self.poll.stop();
        self.schedule(ui);
    }
}
