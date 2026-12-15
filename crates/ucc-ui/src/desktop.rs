// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    ipc::{self, Route, Update, Work},
    model::Vm,
    settings::{resolve_renderer, Preferences},
    view::View,
    Result, FRAME_MS,
};
use i_slint_backend_winit::{
    winit::{
        event::{ElementState, WindowEvent},
        keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey},
    },
    Backend, EventResult, WinitWindowAccessor,
};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use ucc_i18n::Message;
use ucc_ui::Shell;

struct Desktop {
    vm: RefCell<Vm>,
    view: Rc<RefCell<View>>,
    weak: slint::Weak<Shell>,
    sender: mpsc::SyncSender<Work>,
    receiver: mpsc::Receiver<Update>,
    poll: Timer,
    wave: Timer,
    focused: Cell<bool>,
    covered: Cell<bool>,
    mods: Cell<ModifiersState>,
    refresh: Cell<bool>,
    blur: Cell<Option<bool>>,
    power_stale: Cell<bool>,
}
fn compositor() -> &'static str {
    if cfg!(windows) {
        return "DWM";
    }
    let desktop = std::env::var("XDG_CURRENT_DESKTOP")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if desktop.contains("gnome") || std::env::var_os("WAYLAND_DISPLAY").is_none() {
        ""
    } else if desktop.contains("hyprland") {
        "Hyprland"
    } else if desktop.contains("kde") || desktop.contains("plasma") {
        "KWin"
    } else {
        ""
    }
}
fn shortcut(mods: ModifiersState, key: &Key) -> Option<String> {
    let mut pieces = vec![];
    if mods.control_key() {
        pieces.push("Ctrl")
    }
    if mods.alt_key() {
        pieces.push("Alt")
    }
    if mods.shift_key() {
        pieces.push("Shift")
    }
    if mods.super_key() {
        pieces.push("Super")
    }
    let code = match key {
        Key::Character(s) if s.as_str() == " " => "Space".to_string(),
        Key::Character(s) => s.to_uppercase(),
        Key::Named(NamedKey::Control | NamedKey::Alt | NamedKey::Super | NamedKey::Shift) => {
            return None
        }
        Key::Named(k) => format!("{k:?}"),
        _ => return None,
    };
    if pieces.is_empty()
        && !code
            .strip_prefix('F')
            .is_some_and(|n| n.parse::<u8>().is_ok())
    {
        return None;
    }
    pieces.push(&code);
    Some(pieces.join("+"))
}
fn curve_shortcut(mods: ModifiersState, code: PhysicalKey, key: &Key) -> Option<&'static str> {
    if !mods.control_key() || mods.alt_key() || mods.super_key() {
        return None;
    }
    let letter = match key {
        Key::Character(s) => s.as_str(),
        _ => "",
    };
    if code == PhysicalKey::Code(KeyCode::KeyZ) || matches!(letter, "z" | "Z" | "я" | "Я") {
        Some(if mods.shift_key() {
            "curve-redo"
        } else {
            "curve-undo"
        })
    } else if code == PhysicalKey::Code(KeyCode::KeyY) || matches!(letter, "y" | "Y" | "н" | "Н")
    {
        Some("curve-redo")
    } else {
        None
    }
}

impl Desktop {
    fn visible(&self) -> bool {
        self.focused.get() && !self.covered.get()
    }
    fn paint(&self, ui: &Shell) {
        let vm = self.vm.borrow();
        let mut view = self.view.borrow_mut();
        if let Err(e) = view.update(ui, &vm) {
            eprintln!("{e}");
            return;
        }
        let glass = !ui.get_opaque();
        if self.blur.get() != Some(glass) {
            let applied = ui.window().with_winit_window(|win| {
                win.set_transparent(glass);
                win.set_blur(glass);
                #[cfg(windows)]
                if !ucc_ui::dwm::backdrop(win, glass) && glass {
                    view.backend = "";
                    let _ = view.update(ui, &vm);
                }
            });
            self.blur.set(applied.map(|_| glass))
        }
    }
    fn request(&self, full: bool, write: Option<ipc::Call>) {
        let mut vm = self.vm.borrow_mut();
        if vm.pending {
            if full {
                self.refresh.set(true)
            }
            if write.is_some() {
                vm.message = Some(Message::Busy)
            }
            return;
        }
        if !self.visible() && write.is_none() {
            self.refresh.set(true);
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let since = vm.history_since(now, full || !vm.online);
        let work = Work {
            light_mode: if vm.route == ipc::Route(4, 1) {
                vm.selected.min(2)
            } else {
                0
            },
            route: vm.route,
            full: full || !vm.online,
            write,
            since,
            version: vm.draft.revision,
        };
        if self.sender.try_send(work).is_ok() {
            vm.pending = true;
            self.poll.stop();
            self.refresh.set(false)
        }
    }
    fn schedule(&self, ui: &Shell) {
        let vm = self.vm.borrow();
        if vm.poll(self.visible()).is_none() {
            self.poll.stop()
        } else if let Some(ms) = vm.poll(self.visible()).filter(|_| !self.poll.running()) {
            let weak = ui.as_weak();
            self.poll.start(
                TimerMode::SingleShot,
                Duration::from_millis(ms),
                move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.invoke_action("poll".into())
                    }
                },
            );
        }
        if self.power_stale.get()
            || !(vm.pref.animate(vm.power, self.visible())
                && (ui.get_hero()
                    || vm.route == Route(0, 0)
                    || vm.route == Route(2, 2)
                    || (vm.route.0 == 4
                        && vm.search.is_none()
                        && vm
                            .draft
                            .scenes
                            .get(vm.route.1)
                            .is_some_and(|s| s.animated()))))
        {
            self.wave.stop()
        } else if !self.wave.running() {
            let weak = self.weak.clone();
            let view = self.view.clone();
            let mut tick = 0;
            self.wave.start(
                TimerMode::Repeated,
                Duration::from_millis(FRAME_MS),
                move || {
                    if let Some(ui) = weak.upgrade() {
                        if ui.get_hub() == 4 && !ui.get_search() {
                            view.borrow().advance_light(&ui);
                        }
                        if ui.get_hero() {
                            view.borrow_mut().advance_wave(&ui);
                        }
                        tick = (tick + 1) % 3;
                        if tick == 0
                            && ((ui.get_hub() == 0 && ui.get_tab() == 0)
                                || (ui.get_hub() == 2 && ui.get_tab() == 2))
                        {
                            crate::advance_icons(&ui);
                        }
                    }
                },
            );
        }
    }
    fn on_event(&self, ui: &Shell, event: &WindowEvent) -> EventResult {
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
                use i_slint_backend_winit::winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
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
                    let code = match key.physical_key {
                        PhysicalKey::Code(c) => format!("{c:?}"),
                        _ => String::new(),
                    };
                    let label = match code.as_str() {
                        "ArrowUp" => "↑",
                        "ArrowLeft" => "←",
                        "ArrowDown" => "↓",
                        "ArrowRight" => "→",
                        "Enter" => "↵",
                        "Escape" => "Esc",
                        "Backspace" => "⌫",
                        "Tab" => "↹",
                        _ => code
                            .strip_prefix("Key")
                            .or_else(|| code.strip_prefix("Digit"))
                            .unwrap_or(&code),
                    };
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
                        let _ = vm.pref.save();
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
    fn act(&self, ui: &Shell, cmd: &str) {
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
            let spawn_res = std::env::current_exe().and_then(|exe| {
                let mut child = std::process::Command::new(exe);
                child.args(std::env::args_os().skip(1));
                for key in [
                    "DRI_PRIME",
                    "__NV_PRIME_RENDER_OFFLOAD",
                    "__GLX_VENDOR_LIBRARY_NAME",
                    "__EGL_VENDOR_LIBRARY_FILENAMES",
                ] {
                    child.env_remove(key);
                }
                child.spawn()
            });
            match spawn_res {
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
        if (local_removal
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
            ))
            && vm.pref.save().is_err()
        {
            vm.message = Some(Message::Failed)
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
fn detect_system_dark() -> bool {
    if let Ok(t) = std::env::var("GTK_THEME") {
        if t.to_ascii_lowercase().contains("dark") {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            let kde = std::path::PathBuf::from(home).join(".config/kdeglobals");
            if let Ok(text) = std::fs::read_to_string(kde) {
                let lower = text.to_ascii_lowercase();
                if lower.contains("breezelight") || lower.contains("colorscheme=breeze\n") {
                    return false;
                }
            }
        }
    }
    true
}

fn detect_igpu_available() -> bool {
    #[cfg(target_os = "linux")]
    if let Ok(entries) = std::fs::read_dir("/sys/class/drm") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if !s.starts_with("card") || s.contains('-') {
                continue;
            }
            if let Ok(vendor) = std::fs::read_to_string(entry.path().join("device/vendor")) {
                let v = vendor.trim().to_ascii_lowercase();
                if v == "0x8086" || v == "0x1002" {
                    return true;
                }
            }
        }
    }
    false
}

pub fn run(mut live: impl ipc::Client + Send + 'static, mock: bool) -> Result<()> {
    let preferences = if mock {
        Preferences::default()
    } else {
        Preferences::load()
    };
    let system_dark = detect_system_dark();
    let eff_theme = preferences.effective_theme(system_dark);
    let glass = !compositor().is_empty() && !preferences.opaque && eff_theme < 2;
    let on_battery = !mock && live.backup_power().unwrap_or(false);
    let has_igpu = detect_igpu_available();
    let has_gpu_backend = cfg!(feature = "gpu-femtovg");
    let (chosen_renderer, active_label) = resolve_renderer(
        preferences.renderer_mode,
        preferences.renderer_battery_eco,
        on_battery,
        has_igpu,
        has_gpu_backend,
    );
    #[cfg(target_os = "linux")]
    if active_label == "iGPU" {
        std::env::remove_var("DRI_PRIME");
        std::env::remove_var("__NV_PRIME_RENDER_OFFLOAD");
        std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "mesa");
        let mesa_egl = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
        if std::path::Path::new(mesa_egl).exists() {
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", mesa_egl);
        }
    } else if active_label == "dGPU" {
        std::env::set_var("__NV_PRIME_RENDER_OFFLOAD", "1");
        std::env::set_var("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
        let nv_egl = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json";
        if std::path::Path::new(nv_egl).exists() {
            std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", nv_egl);
        }
    }
    let (backend, active_renderer) = match Backend::builder()
        .with_renderer_name(chosen_renderer)
        .with_window_attributes_hook(move |a| {
            a.with_decorations(true)
                .with_transparent(glass)
                .with_blur(glass)
        })
        .build()
    {
        Ok(b) => (b, active_label),
        Err(_) => (
            Backend::builder()
                .with_renderer_name("software")
                .with_window_attributes_hook(move |a| {
                    a.with_decorations(true)
                        .with_transparent(glass)
                        .with_blur(glass)
                })
                .build()?,
            "CPU",
        ),
    };
    slint::platform::set_platform(Box::new(backend))?;
    let ui = Shell::new()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let (updates, receiver) = mpsc::channel();
    let wake = ui.as_weak();
    std::thread::Builder::new()
        .name("ucc-ipc".into())
        .spawn(move || {
            while let Ok(work) = rx.recv() {
                let mut result = ipc::collect(&mut live, work);
                if !result.connected {
                    result
                        .data
                        .insert("fallback", serde_json::json!(live.backup_power()));
                }
                if updates.send(result).is_err()
                    || wake
                        .upgrade_in_event_loop(|ui| ui.invoke_received())
                        .is_err()
                {
                    break;
                }
            }
        })?;
    let mut vm_init = Vm::new(preferences);
    vm_init.system_dark = system_dark;
    vm_init.has_igpu = has_igpu;
    vm_init.active_renderer = active_renderer;
    let controller = Rc::new(Desktop {
        vm: RefCell::new(vm_init),
        view: Rc::new(RefCell::new(View::new(compositor())?)),
        weak: ui.as_weak(),
        sender: tx,
        receiver,
        poll: Timer::default(),
        wave: Timer::default(),
        focused: Cell::new(true),
        covered: Cell::new(false),
        mods: Cell::default(),
        refresh: Cell::default(),
        blur: Cell::default(),
        power_stale: Cell::default(),
    });
    let c = controller.clone();
    ui.on_received(move || {
        let Some(ui) = c.weak.upgrade() else { return };
        if let Ok(result) = c.receiver.try_recv() {
            let mut vm = c.vm.borrow_mut();
            let redraw = vm.online != result.connected
                || result.result.is_some()
                || result.failed.iter().any(|k| vm.data.contains_key(k))
                || result.data.iter().any(|(key, value)| {
                    *key != "GetMonitorDataSince" && vm.data.get(key) != Some(value)
                });
            let prev = vm.power;
            let chart_changed = vm.apply(result);
            if !c.refresh.get() {
                c.power_stale.set(false);
            }
            let redraw =
                redraw || chart_changed || prev != vm.power || vm.queued_water_speed.is_some();
            let water = vm.take_water_request();
            drop(vm);
            if water.is_some() {
                c.request(true, water);
            }
            if c.visible() {
                if redraw && c.vm.borrow().search.is_none() {
                    c.paint(&ui)
                }
                if c.refresh.get() {
                    c.request(true, None)
                }
                c.schedule(&ui);
            }
        }
    });
    let c = controller.clone();
    ui.on_edit(move |k, s| {
        let Some(ui) = c.weak.upgrade() else { return };
        let mut vm = c.vm.borrow_mut();
        vm.edit(&k, s.to_string());
        crate::view::update_pending(&ui, &vm);
        ui.set_dirty(!vm.draft.dirty.is_empty());
        drop(vm);
        if k == "search" {
            c.paint(&ui);
            ui.invoke_top()
        } else if matches!(
            k.as_str(),
            "profile-search"
                | "lang-filter"
                | "rgb-hex"
                | "about-pkg-query"
                | "new-profile-name"
                | "fan-name"
        ) {
            c.paint(&ui);
        }
    });
    let c = controller.clone();
    ui.on_plot(move |idx, horizontal, x, y| {
        c.vm.borrow_mut().edit_curve(idx, horizontal, x, y);
        if let Some(ui) = c.weak.upgrade() {
            c.paint(&ui)
        }
    });
    let c = controller.clone();
    ui.on_action(move |a| {
        if let Some(ui) = c.weak.upgrade() {
            c.act(&ui, &a)
        }
    });
    controller.paint(&ui);
    ui.show()?;
    controller.blur.set(None);
    controller.paint(&ui);
    let c = controller.clone();
    ui.window().on_winit_window_event(move |_, e| {
        c.weak
            .upgrade()
            .map(|ui| c.on_event(&ui, e))
            .unwrap_or(EventResult::Propagate)
    });
    #[cfg(target_os = "linux")]
    if !mock {
        ipc::watch_power(ui.as_weak());
    }
    controller.request(true, None);
    slint::run_event_loop()?;
    Ok(())
}
#[test]
fn shortcut_capture() {
    let ctrl = ModifiersState::CONTROL;
    assert_eq!(
        shortcut(ctrl, &Key::Character("k".into())).as_deref(),
        Some("Ctrl+K")
    );
    assert_eq!(
        shortcut(ctrl, &Key::Named(NamedKey::Space)).as_deref(),
        Some("Ctrl+Space")
    );
    assert_eq!(
        shortcut(ctrl | ModifiersState::SHIFT, &Key::Character("p".into())).as_deref(),
        Some("Ctrl+Shift+P")
    );
    assert!(shortcut(ModifiersState::empty(), &Key::Character("f".into())).is_none());
    assert_eq!(
        shortcut(ModifiersState::empty(), &Key::Named(NamedKey::F3)).as_deref(),
        Some("F3")
    );
}
