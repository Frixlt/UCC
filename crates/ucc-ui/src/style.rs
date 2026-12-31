// SPDX-License-Identifier: GPL-3.0-or-later
use crate::Result;
use serde_json::Value;
use slint::{Color, SharedString};
use ucc_i18n::{Language, Message::*};
use ucc_ui::{Labels, Palette};

pub fn labels(lang: Language) -> Labels {
    let t = |key| SharedString::from(lang.text(key));
    Labels {
        hubs: [
            Overview,
            Profiles,
            Cooling,
            Power,
            Devices,
            Extensions,
            Settings,
            Diagnostics,
            Messages,
            DgpuTab,
        ]
        .map(t)
        .as_slice()
        .into(),
        summary: t(Summary),
        center: t(Center),
        profile_name: t(ProfileName),
        battery_word: t(Battery),
        status_word: t(StatusWord),
        appearance: t(Appearance),
        control_center_title: t(ControlCenterTitle),
        monitor: t(Monitor),
        cooling_word: t(Cooling),
        ble_word: t(CoolerShort),
        pump_word: t(Pump),
        fan_word: t(Fans),
        all_profiles: t(AllProfiles),
        edit_dashboard: t(EditDashboard),
        configure: t(Configure),
        charge_limit: t(ChargeLimit),
        fan_boost: t(FanBoost),
        lighting_word: t(Lighting),
        display_brightness: t(Screenshot),
        display_refresh_switch: t(DisplayRefreshSwitch),
        refresh_mode_off: t(RefreshModeOff),
        refresh_mode_notify: t(RefreshModeNotify),
        refresh_mode_force: t(RefreshModeForce),
        target_refresh_rate: t(TargetRefreshRate),
        show_all_modules: t(ShowAllModules),
        split_view: t(SplitView),
        unified_view: t(UnifiedView),
        threads_view: t(ThreadsView),
        metrics_title: t(MetricsTitle),
        choose_metrics: t(ChooseMetrics),
        logical_cpus: t(LogicalCpus),
        load_word: t(LoadWord),
        cpu_average: t(CpuAverage),
        average_only: t(AverageOnly),
        average_word: t(AverageWord),
        peak_word: t(PeakWord),
        thread_hint: t(ThreadHint),
        pause: t(Pause),
        resume: t(Resume),
        refresh_rate: t(RefreshRate),
        fast_focused: t(Fast),
        all: t(All),
        none_sel: t(NoneSel),
        new_profile: t(NewProfile),
        search_profiles: t(SearchProfiles),
        catalog: t(ProfilesTab),
        pin: t(Pin),
        unpin: t(Unpin),
        apply: t(Apply),
        activate: t(Use),
        duplicate: t(CloneProfile),
        save: t(Save),
        discard: t(Discard),
        rename: t(Rename),
        delete_word: t(Delete),
        builtin_note: t(BuiltinNote),
        params_tab: t(ParamsTab),
        power_cpu_tab: t(PowerCpuTab),
        level_mode: t(LevelMode),
        cooling_preset: t(CoolingPreset),
        manage: t(Manage),
        auto_wc: t(AutoWc),
        kb_brightness: t(KeysLevel),
        set_kb_on_activate: t(SetKbOnActivate),
        brightness_colon: t(BrightnessColon),
        view_changes: t(ViewChanges),
        discard_all: t(DiscardAll),
        go_to: t(GoTo),
        based_on: t(BasedOn),
        create_word: t(CreateWord),
        gpu_tdp_title: t(GpuTdpTitle),
        gpu_base_label: t(GpuBaseLabel),
        custom_charge_hint: t(CustomChargeHint),
        edit_dashboard_btn: t(EditDashboardBtn),
        reset_default: t(ResetDefault),
        done_word: t(DoneWord),
        restore_builtins: t(RestoreBuiltins),
        status_ok_short: t(StatusOkShort),
        status_off_short: t(StatusOffShort),
        platform_defaults: t(Defaults),
        customize: t(Manual),
        reset: t(Reset),
        private_l2: t(PrivateL2),
        shared_l2: t(SharedL2),
        on_source_change: t(OnSourceChange),
        edit_curve_word: t(EditCurveWord),
        compare: t(CompareProfiles),
        compare_assigned: t(CompareAssigned),
        now_word: t(Now),
        assigned_to: t(AssignedTo),
        assigned_hint: t(AssignedHint),
        apply_temporarily: t(Temporary),
        revert: t(Reset),
        auto_by_curves: t(AutoByCurves),
        manual_mode: t(ManualMode),
        pump_curve_note: t(PumpCurveNote),
        water_fan_curve: t(WaterFanCurve),
        edit_curve: t(EditCurve),
        battery_and_charge: t(BatteryAndCharge),
        sleep_and_wake: t(SleepAndWake),
        active_profile_policy: t(ActiveProfilePolicy),
        cpu_pcie_matrix: t(CpuPcieMatrix),
        power_policy_enabled: t(PowerPolicyEnabled),
        wake_lid_kb: t(Wake),
        charging_profile: t(ChargingProfile),
        charging_priority: t(ChargingPriority),
        charge_from: t(ChargeFrom),
        charge_to: t(ChargeTo),
        source: t(Source),
        power_mode: t(Mode),
        rescan: t(Scan),
        gpu_limits: t(GpuLimits),
        gpu_profile: t(GpuProfile),
        gpu_budget_hint: t(GpuBudgetHint),
        gpu_sleep_hint: t(GpuSleepHint),
        gpu_tuning_title: t(GpuTuningTitle),
        gpu_core_offset: t(GpuCoreOffset),
        gpu_mem_offset: t(GpuMemOffset),
        gpu_mem_rate_hint: t(GpuMemRateHint),
        gpu_locked_clocks: t(GpuLockedClocks),
        gpu_locked_min: t(GpuLockedMin),
        gpu_locked_max: t(GpuLockedMax),
        gpu_vf_undervolt: t(GpuVfUndervolt),
        gpu_target_voltage: t(GpuTargetVoltage),
        gpu_boost_offset: t(GpuBoostOffset),
        gpu_vf_unavailable: t(GpuVfUnavailable),
        gpu_vf_stock: t(GpuVfStock),
        gpu_vf_tuned: t(GpuVfTuned),
        gpu_vf_operating: t(GpuVfOperating),
        gpu_apply_undervolt: t(GpuApplyUndervolt),
        gpu_reset_stock: t(GpuResetStock),
        gpu_tuning_unsupported: t(GpuTuningUnsupported),
        mux_restart: t(MuxRestart),
        nvidia_processes: t(NvidiaProcesses),
        no_processes: t(NoProcesses),
        devices_list: t(DevicesList),
        copy_word: t(Copy),
        selected: t(Selected),
        clear: t(Clear),
        backlight: t(Backlight),
        brightness: t(Brightness),
        color_label: t(Color),
        effect: t(Effect),
        speed: t(Speed),
        ucc_control: t(UccControl),
        unsupported: t(Unsupported),
        coming_v2: t(Coming),
        coming_hint: t(ComingHint),
        language_title: t(Lang),
        find_language: t(FindLang),
        lang_not_found: t(LangNotFound),
        interface_title: t(InterfaceTitle),
        theme: t(Theme),
        theme_auto: t(ThemeAuto),
        dark: t(Dark),
        light: t(Light),
        hc_dark: t(HcDark),
        hc_light: t(HcLight),
        render_title: t(RenderTitle),
        render_cpu: t(RenderCpu),
        render_igpu: t(RenderIgpu),
        render_igpu_tip: t(RenderIgpuTip),
        render_dgpu: t(RenderDgpu),
        render_battery_eco: t(RenderBatteryEco),
        render_battery_hint: t(RenderBatteryHint),
        render_restart_label: t(RenderRestartNeeded),
        pkg_search_hint: t(PkgSearchHint),
        source_code: t(SourceCode),
        service_version: t(ServiceVersion),
        model_word: t(ModelWord),
        motion: t(Motion),
        motion_off: t(MotionOff),
        motion_economy: t(MotionEconomy),
        motion_full: t(MotionFull),
        motion_battery_save: t(MotionBatterySave),
        motion_battery_hint: t(MotionBatteryHint),
        opacity_density: t(OpacityDensity),
        search_ucc: t(SearchUcc),
        search_hint: t(SearchHint),
        shortcut: t(Shortcut),
        press_shortcut: t(Press),
        reset_shortcut: t(ResetShortcut),
        import_qt: t(Import),
        layout_title: t(LayoutTitle),
        navigation: t(Navigation),
        full: t(Full),
        rail: t(Rail),
        overview_layout: t(Start),
        glass_title: t(GlassTitle),
        window: t(Window),
        sidebar: t(Sidebar),
        link_to_window: t(LinkToWindow),
        card_density: t(CardDensity),
        surface_tint: t(SurfaceTint),
        tint_neutral: t(TintNeutral),
        tint_theme: t(TintTheme),
        tint_accent: t(TintAccent),
        blur_mode: t(BlurMode),
        auto_word: t(Automatic),
        on: t(On),
        off: t(Off),
        opaque: t(Opaque),
        compositor: t(Compositor),
        hotkeys_card: t(HotkeysCard),
        ec_controls_card: t(EcControlsTitle),
        hardware_details: t(HardwareDetails),
        daemon_driver: t(DaemonDriver),
        leases: t(Leases),
        no_leases: t(NoLeases),
        charging_profile_desc: Default::default(),
        charging_priority_desc: Default::default(),
        more_below: t(MoreBelow),
        battery_cells: t(BatteryCells),
        color_wheel_title: t(ColorWheelTitle),
        save_color: t(SaveColor),
        saved_colors: t(SavedColors),
        lighting_profiles: t(LightingProfiles),
        freeze_fx: t(FreezeFx),
        fx_paint: t(FxPaint),
        fx_pick: t(FxPick),
        fx_test: t(FxTest),
        fx_copy: t(FxCopy),
        fx_palette: t(FxPalette),
        fx_single: t(FxSingle),
        fx_saved: t(FxSaved),
        fx_built: t(FxBuilt),
        backlight_preview: t(BacklightPreview),
        undo_word: t(UndoWord),
        redo_word: t(RedoWord),
        curve_hint_short: t(CurveHintShort),
        actual_word: t(ActualWord),
        target_forecast_word: t(TargetForecastWord),
        about_ucc: t(About),
        overview_word: t(Overview),
        licenses_word: t(LicensesTab),
        packages_word: t(PackagesTab),
        credits_word: t(CreditsTab),
        no_events: t(NoEvents),
        no_events_hint: t(NoEventsHint),
        asleep: t(Asleep),
        messages_title: t(Messages),
        offline: t(Offline),
        connected: t(Connected),
        pending: t(Pending),
        refresh: t(Refresh),
        close: t(Close),
        back: t(Back),
        import_word: t(Import),
        export_word: t(Export),
        file_path: t(Path),
        yes_no_on: t(On),
        no_warranty: t(NoWarranty),
        author_title: t(AuthorTitle),
        author_desc: t(AuthorDesc),
        thanks_title: t(ThanksTitle),
        thanks_note: t(ThanksNote),
        thanks_notemaster: t(ThanksNoteMaster),
        thanks_nanomatters: t(ThanksNanomatters),
        thanks_tuxedo: t(ThanksTuxedo),
        thanks_lact: t(ThanksLact),
        extensions_20: "WIP".into(),
    }
}

pub const THEMES: [&str; 4] = ["dark", "light", "hcDark", "hcLight"];

pub fn tokens() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "../../../docs/design/v2-phase-a/tokens.json"
    ))?)
}

fn mix_rgb(base: Color, accent: Color, t: f32) -> Color {
    if t <= 0.0 {
        return base;
    }
    let lerp = |a: u8, b: u8| -> u8 {
        ((f32::from(a) * (1.0 - t) + f32::from(b) * t).round()).clamp(0.0, 255.0) as u8
    };
    Color::from_rgb_u8(
        lerp(base.red(), accent.red()),
        lerp(base.green(), accent.green()),
        lerp(base.blue(), accent.blue()),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn palette(
    all: &Value,
    index: i32,
    window: i32,
    side: i32,
    density_idx: i32,
    tint_idx: i32,
    opaque: bool,
) -> Result<Palette> {
    let t = &all[*THEMES.get(index as usize).ok_or("unknown theme")?];
    let color = |group: &str, name: &str| -> Result<Color> {
        let hex = t[group][name]["$value"]["hex"]
            .as_str()
            .and_then(|v| v.strip_prefix('#'))
            .ok_or("missing sRGB token")?;
        let alpha = t[group][name]["$value"]["alpha"].as_f64().unwrap_or(1.0) as f32;
        Ok(Color::from_argb_encoded(0xff000000 | u32::from_str_radix(hex, 16)?).with_alpha(alpha))
    };

    let hc = index >= 2;
    let w = if opaque || hc {
        1.0
    } else {
        (window.clamp(60, 100) as f32) / 100.0
    };
    let s = if opaque || hc {
        1.0
    } else {
        (side.clamp(55, 100) as f32) / 100.0
    };
    let card_add = [0.05f32, 0.10, 0.15, 1.00][density_idx.clamp(0, 3) as usize];
    let c = if opaque || hc {
        1.0
    } else {
        (w + card_add).min(1.0)
    };
    let floor = t["alpha"]["textFloor"]["$value"]
        .as_f64()
        .ok_or("textFloor")? as f32;
    let guard = |a: f32| {
        if a < floor {
            (floor - a) / (1.0 - a)
        } else {
            0.0
        }
    };

    let accent = color("accent", "default")?;
    let tint = if hc {
        0.0
    } else {
        [0.0f32, 0.025, 0.05][tint_idx.clamp(0, 2) as usize]
    };

    let base = mix_rgb(color("surface", "0")?, accent, tint);
    let sidebar = mix_rgb(color("surface", "sidebar")?, accent, tint);
    let glass_alpha = if hc { 1.0 } else { 0.12 };

    Ok(Palette {
        window: base.with_alpha(w),
        sidebar: sidebar.with_alpha(s),
        window_guard: base.with_alpha(guard(w)),
        side_guard: sidebar.with_alpha(guard(s)),
        card: color("surface", "1")?.with_alpha(c),
        solid: color("surface", "2")?,
        line: color("border", "subtle")?,
        strong: color("border", "strong")?,
        glass: color("border", "glass")?.with_alpha(glass_alpha),
        ink: color("text", "primary")?,
        sub: color("text", "secondary")?,
        mut_fg: color("text", "muted")?,
        accent,
        accent_hover: color("accent", "hover")?,
        on: color("accent", "on")?,
        ok: color("status", "success")?,
        warn: color("status", "warning")?,
        bad: color("status", "danger")?,
        info: color("status", "info")?,
        gpu: color("chart", "gpu")?,
        vram: color("chart", "vram")?,
        fan_w: color("chart", "fans")?,
        light_w: color("chart", "illumination")?,
        cursor: color("chart", "cursor")?,
        sleep: color("badge", "d3cold")?,
        lease: color("badge", "lease")?,
        hw_locked: color("badge", "hwLocked")?,
    })
}
