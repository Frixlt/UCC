// SPDX-License-Identifier: GPL-3.0-or-later
mod activation;
mod events;
pub(crate) mod respawn;
mod shortcuts;
mod system;

use crate::{
    ipc::{self, Route, Update, Work},
    model::Vm,
    settings::{resolve_renderer, Preferences},
    view::View,
    Result, FRAME_MS,
};
use i_slint_backend_winit::{
    winit::keyboard::ModifiersState, Backend, EventResult, WinitWindowAccessor,
};
use slint::{ComponentHandle, Timer, TimerMode};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::mpsc,
    time::Duration,
};
use system::{compositor, detect_igpu_available, detect_system_dark, unix_millis};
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
    read_only_preview: bool,
    pending_token: activation::PendingToken,
}

impl Desktop {
    fn visible(&self) -> bool {
        self.focused.get() && !self.covered.get()
    }

    fn activate_window(&self, ui: &Shell) {
        let _token = activation::take_pending_token(&self.pending_token);
        let _ = ui.show();
        ui.window().with_winit_window(|win| {
            win.set_minimized(false);
            win.set_visible(true);
            win.focus_window();
        });
        self.focused.set(true);
        self.covered.set(false);
        self.request(true, None);
        self.paint(ui);
        self.schedule(ui);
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
        if self.read_only_preview && write.as_ref().is_some_and(ipc::Call::is_mutating) {
            vm.failure = "Read-only preview mode: mutating action blocked".into();
            vm.message = Some(Message::Failed);
            return;
        }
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
        let now = unix_millis();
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
}

fn configure_window_attrs(
    attrs: i_slint_backend_winit::winit::window::WindowAttributes,
    glass: bool,
) -> i_slint_backend_winit::winit::window::WindowAttributes {
    let attrs = attrs
        .with_decorations(true)
        .with_transparent(glass)
        .with_blur(glass);
    #[cfg(target_os = "linux")]
    let attrs = {
        use i_slint_backend_winit::winit::platform::wayland::WindowAttributesExtWayland;
        use i_slint_backend_winit::winit::platform::x11::WindowAttributesExtX11;
        let attrs = WindowAttributesExtWayland::with_name(attrs, "ucc-ui", "ucc-ui");
        WindowAttributesExtX11::with_name(attrs, "ucc-ui", "ucc-ui")
    };
    attrs
}

pub fn run(mut live: impl ipc::Client + Send + 'static, mock: bool, lab_mode: bool) -> Result<()> {
    let preferences = if mock {
        Preferences::default()
    } else {
        Preferences::load()
    };
    let system_dark = detect_system_dark();
    let eff_theme = preferences.effective_theme(system_dark);
    let glass = !compositor().is_empty() && !preferences.opaque && eff_theme < 2;
    respawn::sweep_stale_respawn_snapshots();
    let respawn_load = respawn::take_respawn_snapshot();
    let pending_snap = respawn_load.snapshot;
    let on_battery = if mock {
        false
    } else if let Some(hint) = pending_snap.as_ref().and_then(|s| s.power_hint) {
        hint == crate::settings::PowerSource::Battery
    } else {
        live.backup_power().unwrap_or(false)
    };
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
    system::apply_gpu_env(active_label);
    let (backend, active_renderer) = match Backend::builder()
        .with_renderer_name(chosen_renderer)
        .with_window_attributes_hook(move |a| configure_window_attrs(a, glass))
        .build()
    {
        Ok(b) => (b, active_label),
        Err(err) => {
            eprintln!(
                "ucc-ui: renderer '{chosen_renderer}' init failed ({err}); falling back to CPU"
            );
            (
                Backend::builder()
                    .with_renderer_name("software")
                    .with_window_attributes_hook(move |a| configure_window_attrs(a, glass))
                    .build()?,
                "CPU",
            )
        }
    };
    slint::platform::set_platform(Box::new(backend))?;
    let ui = Shell::new()?;
    let (tx, rx) = mpsc::sync_channel(1);
    let (updates, receiver) = mpsc::channel();
    // Read and clear startup activation env vars BEFORE spawning `ucc-ipc` or
    // any other background thread to avoid POSIX env data races / UB.
    let _startup_activation_token = activation::read_startup_activation_token();
    if _startup_activation_token.is_some() {
        activation::clear_startup_activation_token();
    }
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
    if lab_mode
        || std::env::var_os("UCC_LAB").is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        vm_init.lab.enabled = true;
        vm_init.lab.open = true;
    }
    let pending_scroll_y = pending_snap.as_ref().and_then(|s| s.scroll_y);
    if let Some(snap) = pending_snap {
        vm_init.restore_respawn_snapshot(snap);
    }
    vm_init.respawn_count = vm_init.respawn_count.max(respawn_load.count_floor);
    if respawn_load.failed {
        vm_init.failure = "Failed to restore respawn state".into();
        vm_init.message = Some(Message::Failed);
    }
    let read_only_preview = !mock && ipc::is_read_only_preview();
    let pending_token = activation::PendingToken::default();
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
        read_only_preview,
        pending_token: pending_token.clone(),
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
            let mut redraw =
                redraw || chart_changed || prev != vm.power || vm.queued_water_speed.is_some();
            let auto_respawn_snap = if prev != crate::settings::PowerSource::Battery
                && vm.should_auto_respawn_for_battery_eco()
            {
                match vm.pref.save() {
                    Ok(()) => {
                        let mut snap = vm.snapshot_for_respawn();
                        snap.scroll_y = Some(ui.get_scroll_y());
                        Some(snap)
                    }
                    Err(err) => {
                        eprintln!("auto-respawn aborted: {err}");
                        vm.failure = err.to_string().chars().take(100).collect();
                        vm.message = Some(Message::Failed);
                        redraw = true;
                        None
                    }
                }
            } else {
                None
            };
            let water = vm.take_water_request();
            drop(vm);
            if let Some(snap) = auto_respawn_snap {
                match respawn::respawn_process(&snap) {
                    Ok(_) => {
                        let _ = slint::quit_event_loop();
                        return;
                    }
                    Err(err) => {
                        eprintln!("auto-respawn aborted: {err}");
                        let mut vm = c.vm.borrow_mut();
                        vm.failure = err.to_string().chars().take(100).collect();
                        vm.message = Some(Message::Failed);
                        drop(vm);
                        c.paint(&ui);
                    }
                }
            }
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
                | "new-fan-name"
                | "save-fan-name"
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
    if let Some(y) = pending_scroll_y.filter(|v| v.is_finite()) {
        ui.invoke_set_scroll_y(y.clamp(-1_000_000.0, 0.0));
    }
    controller.blur.set(None);
    controller.paint(&ui);
    let c = controller.clone();
    ui.window().on_winit_window_event(move |_, e| {
        c.weak
            .upgrade()
            .map(|ui| c.on_event(&ui, e))
            .unwrap_or(EventResult::Propagate)
    });
    let _activation = if mock {
        activation::ActivationHandle::none(false)
    } else {
        activation::register(ui.as_weak(), pending_token, read_only_preview)
    };
    #[cfg(target_os = "linux")]
    if !mock {
        ipc::watch_power(ui.as_weak());
    }
    controller.request(true, None);
    slint::run_event_loop()?;
    drop(_activation);
    Ok(())
}
