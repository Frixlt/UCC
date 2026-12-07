// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * UCC GNOME Shell Extension
 *
 * System tray applet for the Uniwill Control Center daemon (uccd).
 * Provides monitoring, profile switching, hardware toggles, and
 * water cooler control — mirroring the KDE Plasma applet.
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 */

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import GObject from 'gi://GObject';
import St from 'gi://St';
import Clutter from 'gi://Clutter';
import Shell from 'gi://Shell';

import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as Slider from 'resource:///org/gnome/shell/ui/slider.js';

import { UccdClient } from './uccdClient.js';

// Helpers

let _hasBoxOrientation = null;
function boxOrientationProps(vertical) {
    if (_hasBoxOrientation === null) {
        _hasBoxOrientation = 'orientation' in St.BoxLayout.prototype;
    }
    return _hasBoxOrientation
        ? { orientation: vertical ? Clutter.Orientation.VERTICAL : Clutter.Orientation.HORIZONTAL }
        : { vertical };
}

const PUMP_LABELS = ['High', 'Max', 'Low', 'Medium', 'Off'];

function arraysEqual(a, b) {
    if (!a || !b || a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
        if (a[i] !== b[i]) return false;
    }
    return true;
}

function setLabelText(label, text) {
    if (label && label.text !== text) {
        label.text = text;
    }
}

/** Create a label pair: "CPU Temp 68 degC" */
function labelRow(labelText) {
    const box = new St.BoxLayout({
        style_class: 'ucc-metric-row',
        x_expand: true,
    });
    const nameLabel = new St.Label({
        text: labelText,
        style_class: 'ucc-metric-name',
        x_expand: true,
        y_align: Clutter.ActorAlign.CENTER,
    });
    const valueLabel = new St.Label({
        text: '—',
        style_class: 'ucc-metric-value',
        y_align: Clutter.ActorAlign.CENTER,
    });
    box.add_child(nameLabel);
    box.add_child(valueLabel);
    return { box, nameLabel, valueLabel };
}

/** Map raw power state string to display string. */
function mapPowerState(raw) {
    if (raw === 'power_type_c') return 'Type-C';
    if (raw === 'power_ac')  return 'AC';
    if (raw === 'power_bat') return 'Battery';
    if (raw === 'power_wc')  return 'AC w/ Water Cooler';
    return raw ?? '—';
}

/**
 * Unwrap a QSettings @ByteArray()-encoded INI value.
 *
 * Qt's QSettings (IniFormat) stores QByteArray values as:
 * key="@ByteArray(payload)"
 * with all inner quotes and backslashes escaped (\" and \\).
 *
 * GLib.KeyFile.get_value() returns the raw line value, so we must:
 * 1. Strip the surrounding double-quotes
 * 2. Unescape QSettings::IniFormat sequences (\xNN, \\, \", \n, \r, \t, \0)
 * 3. Strip the @ByteArray(...) wrapper
 * before JSON.parse() can consume the payload.
 */
function unwrapQByteArray(raw) {
    if (!raw) return raw;
    let val = raw;
    // 1. Strip surrounding double-quotes added by QSettings IniFormat
    if (val.startsWith('"') && val.endsWith('"'))
        val = val.slice(1, -1);
    // 2. Unescape QSettings::IniFormat sequences (\xNN, \\, \", \n, \r, \t, \0)
    //    Collect raw bytes so multi-byte UTF-8 sequences (e.g. Cyrillic) decode intact.
    const bytes = [];
    const encoder = new TextEncoder();
    for (let i = 0; i < val.length; i++) {
        if (val[i] === '\\' && i + 1 < val.length) {
            const next = val[i + 1];
            if (next === 'x' && i + 3 < val.length && /^[0-9a-fA-F]{2}$/.test(val.slice(i + 2, i + 4))) {
                bytes.push(parseInt(val.slice(i + 2, i + 4), 16));
                i += 3;
                continue;
            }
            switch (next) {
                case '\\': bytes.push(0x5c); i++; continue;
                case '"':  bytes.push(0x22); i++; continue;
                case 'n':  bytes.push(0x0a); i++; continue;
                case 'r':  bytes.push(0x0d); i++; continue;
                case 't':  bytes.push(0x09); i++; continue;
                case '0':  bytes.push(0x00); i++; continue;
                default: {
                    const cp = val.codePointAt(i + 1);
                    if (cp < 0x80) {
                        bytes.push(cp);
                    } else {
                        for (const b of encoder.encode(String.fromCodePoint(cp)))
                            bytes.push(b);
                    }
                    i += cp > 0xffff ? 2 : 1;
                    continue;
                }
            }
        }
        const cp = val.codePointAt(i);
        if (cp < 0x80) {
            bytes.push(cp);
        } else {
            for (const b of encoder.encode(String.fromCodePoint(cp)))
                bytes.push(b);
            if (cp > 0xffff) i++;
        }
    }
    val = new TextDecoder('utf-8').decode(Uint8Array.from(bytes));
    // 3. Strip @ByteArray(...) wrapper
    const m = val.match(/^@ByteArray\((.*)\)$/s);
    return m ? m[1] : val;
}

// Indicator

const UccIndicator = GObject.registerClass(
class UccIndicator extends PanelMenu.Button {

    _init() {
        super._init(0.5, 'UCC');
        this._destroyed = false;
        this._connectionGeneration = 0;
        this._pendingReads = new Map();
        this._inFlightWrites = new Map();
        this._slowPollQueued = false;
        this._profilesReloadQueued = false;
        this._updatingControls = false;
        this._lastBrightnessSent = null;
        this._lastWcFanSent = null;

        // Panel icon - use the project's own tray icon (installed to share/icons/hicolor)
        this._icon = new St.Icon({
            icon_name: 'ucc-tray',
            style_class: 'system-status-icon',
        });
        this.add_child(this._icon);

        // D-Bus client
        this._client = new UccdClient();

        // Cached state
        this._state = {
            connected: false,
            // Monitoring
            cpuTemp: -1, gpuTemp: -1,
            cpuFreq: -1, gpuFreq: -1,
            cpuPower: -1, gpuPower: -1,
            cpuFanRPM: -1, gpuFanRPM: -1,
            cpuFanPct: -1, gpuFanPct: -1,
            wcFanSpeed: -1, wcPumpLevel: -1,
            wcConnected: false,
            // System info
            laptopModel: '', cpuModel: '', gpuModel: '',
            // Profiles
            profileNames: [], profileIds: [],
            activeProfileId: '', activeProfileName: '',
            fanProfileNames: [], fanProfileIds: [],
            activeProfileFanId: '',
            keyboardProfileNames: [], keyboardProfileIds: [],
            keyboardProfilesData: [],
            activeKeyboardProfileId: '',
            powerState: '',
            // Hardware
            webcamEnabled: false, fnLock: false,
            displayBrightness: 50,
            // Water cooler
            waterCoolerSupported: false,
            wcEnabled: false,
            wcAutoControl: true,
            wcFanPercent: 50,
            wcPumpVoltageCode: 4,
            wcLedEnabled: false,
            wcLedR: 255, wcLedG: 0, wcLedB: 0, wcLedMode: 0,
        };

        // Timers
        this._fastTimerId = 0;
        this._slowTimerId = 0;

        // Build the popup UI
        this._buildPopup();
        this._menuOpenChangedId = this.menu.connect('open-state-changed', (_menu, open) => {
            if (open && !this._destroyed && this.visible) {
                if (this._state.connected) {
                    this._startTimers();
                    if (!this._profilesLoaded || this._activeTab === 'profile') {
                        this._loadProfiles();
                    }
                    if (!this._activeTab || this._activeTab === 'dashboard') this._pollMetrics();
                    this._pollSlowState();
                }
            } else if (!open) {
                this._slowPollQueued = false;
                if (this._profilesReloadQueued) this._profilesLoaded = false;
                this._profilesReloadQueued = false;
                this._stopTimers();
            }
        });

        // Watch daemon
        this._client.watch(connected => {
            if (this._destroyed) return;
            this._connectionGeneration++;
            this._uccrcCancellable?.cancel();
            this._uccrcCancellable = null;
            this._pendingReads.clear();
            this._inFlightWrites?.clear();
            this._slowPollQueued = false;
            this._profilesReloadQueued = false;
            this._capabilitiesLoaded = false;
            this._profilesLoaded = false;
            this._lastBrightnessSent = null;
            this._lastWcFanSent = null;
            this._state.connected = connected;
            this._updateConnectionUI();
            if (connected) {
                this._loadCapabilities();
                if (this.menu?.isOpen) {
                    this._startTimers();
                    this._loadProfiles();
                    if (!this._activeTab || this._activeTab === 'dashboard') this._pollMetrics();
                    this._pollSlowState();
                }
            } else {
                this._stopTimers();
                this._resetDisconnectedMetrics();
            }
        });

        // Watch ~/.config/uccrc for changes (so we pick up edits from the GUI)
        this._uccrcPath = GLib.build_filenamev([GLib.get_user_config_dir(), 'uccrc']);
        this._uccrcMonitor = null;
        this._uccrcCancellable = null;
        this._startUccrcMonitor();
        this.connect('destroy', () => this._cleanup());
    }

    // Popup layout

    _buildPopup() {
        // Tab bar
        const tabItem = new PopupMenu.PopupBaseMenuItem({ reactive: false, can_focus: false });
        this._tabBar = new St.BoxLayout({ style_class: 'ucc-tab-bar', x_expand: true });
        tabItem.add_child(this._tabBar);
        this.menu.addMenuItem(tabItem);

        this._tabs = {};
        this._tabButtons = {};
        const tabDefs = [
            ['dashboard', 'Dashboard'],
            ['profile',   'Profile'],
            ['hardware',  'Hardware'],
        ];
        // Water cooler tab added conditionally later

        for (const [id, label] of tabDefs) {
            this._addTab(id, label);
        }

        // Separator
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Tab content container
        const contentItem = new PopupMenu.PopupBaseMenuItem({
            reactive: false,
            can_focus: false,
        });
        this._contentBin = new St.Bin({
            x_expand: true,
            y_expand: true,
        });
        contentItem.add_child(this._contentBin);
        this.menu.addMenuItem(contentItem);

        // Build each tab's content
        this._buildDashboardTab();
        this._buildProfileTab();
        this._buildHardwareTab();
        this._buildWaterCoolerTab(); // built but hidden until supported

        // Separator before footer
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        // Footer: connection status + power state
        const footerItem = new PopupMenu.PopupBaseMenuItem({ reactive: false, can_focus: false });
        const footerBox = new St.BoxLayout({ style_class: 'ucc-footer', x_expand: true });
        this._connLabel = new St.Label({
            text: 'Disconnected',
            style_class: 'ucc-conn-label ucc-disconnected',
            x_expand: true,
        });
        this._powerLabel = new St.Label({
            text: '',
            style_class: 'ucc-power-label',
        });
        footerBox.add_child(this._connLabel);
        footerBox.add_child(this._powerLabel);
        footerItem.add_child(footerBox);
        this.menu.addMenuItem(footerItem);

        // Select default tab
        this._selectTab('dashboard');
    }

    _addTab(id, label) {
        const btn = new St.Button({
            label,
            style_class: 'ucc-tab-button',
            toggle_mode: true,
            can_focus: true,
            x_expand: true,
        });
        btn.connect('clicked', () => this._selectTab(id));
        this._tabBar.add_child(btn);
        this._tabButtons[id] = btn;
    }

    _selectTab(id) {
        if (this._activeTab === id) {
            const btn = this._tabButtons[id];
            if (btn && !btn.checked) btn.checked = true;
            return;
        }
        this._activeTab = id;
        for (const [tid, btn] of Object.entries(this._tabButtons)) {
            btn.checked = (tid === id);
        }
        const content = this._tabs[id];
        if (content) {
            this._contentBin.set_child(content);
        }
        if (id === 'dashboard') {
            if (this.menu?.isOpen && this._state.connected && !this._destroyed && this.visible) {
                this._startFastTimer();
                this._pollMetrics();
            }
        } else {
            this._stopFastTimer();
        }
        if (id === 'profile' && this.menu?.isOpen && this._state.connected) {
            this._loadProfiles();
        }
        if ((id === 'hardware' || id === 'profile' || id === 'watercooler') &&
            this.menu?.isOpen && this._state.connected) {
            this._pollSlowState();
        }
    }

    // Dashboard tab

    _buildDashboardTab() {
        const box = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-tab-content',
            x_expand: true,
        });

        // System model title (hidden when empty)
        this._sysModelLabel = new St.Label({
            text: '',
            style_class: 'ucc-system-model',
        });
        this._sysModelLabel.visible = false;
        box.add_child(this._sysModelLabel);

        // CPU Section
        this._cpuTitleLabel = new St.Label({
            text: 'CPU',
            style_class: 'ucc-cpu-gpu-model',
        });
        box.add_child(this._cpuTitleLabel);

        const cpuGrid = new St.BoxLayout({ ...boxOrientationProps(true), style_class: 'ucc-grid' });
        this._lCpuTemp  = labelRow('Temp');   cpuGrid.add_child(this._lCpuTemp.box);
        this._lCpuFreq  = labelRow('Freq');   cpuGrid.add_child(this._lCpuFreq.box);
        this._lCpuPower = labelRow('Power');  cpuGrid.add_child(this._lCpuPower.box);
        this._lCpuFan   = labelRow('Fan');    cpuGrid.add_child(this._lCpuFan.box);
        box.add_child(cpuGrid);

        // GPU Section
        this._gpuTitleLabel = new St.Label({
            text: 'GPU',
            style_class: 'ucc-cpu-gpu-model',
        });
        box.add_child(this._gpuTitleLabel);

        const gpuGrid = new St.BoxLayout({ ...boxOrientationProps(true), style_class: 'ucc-grid' });
        this._lGpuTemp  = labelRow('Temp');   gpuGrid.add_child(this._lGpuTemp.box);
        this._lGpuFreq  = labelRow('Freq');   gpuGrid.add_child(this._lGpuFreq.box);
        this._lGpuPower = labelRow('Power');  gpuGrid.add_child(this._lGpuPower.box);
        this._lGpuFan   = labelRow('Fan');    gpuGrid.add_child(this._lGpuFan.box);
        box.add_child(gpuGrid);

        // Water cooler metrics (hidden until supported)
        this._wcMetricsBox = new St.BoxLayout({ ...boxOrientationProps(true), style_class: 'ucc-grid' });
        this._wcMetricsBox.visible = false;
        this._wcMetricsBox.add_child(new St.Label({ text: 'Water Cooler', style_class: 'ucc-cpu-gpu-model' }));
        this._lWcFan  = labelRow('Fan');   this._wcMetricsBox.add_child(this._lWcFan.box);
        this._lWcPump = labelRow('Pump');  this._wcMetricsBox.add_child(this._lWcPump.box);
        box.add_child(this._wcMetricsBox);

        this._tabs['dashboard'] = box;
    }

    // Profile tab (GNOME-native PopupMenu with radio-dot ornaments,
    //               like the Power Mode / Wi-Fi / Bluetooth selectors)

    _buildProfileTab() {
        // Scrollable container (St.ScrollView + St.BoxLayout) populated with
        // _makeChooserRow() items for profile and fan profile selection.
        const scroll = new St.ScrollView({
            style_class: 'ucc-profile-scroll',
            x_expand: true,
            y_expand: true,
            overlay_scrollbars: true,
        });
        const box = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-tab-content',
            x_expand: true,
        });
        scroll.set_child(box);

        // System Profile
        box.add_child(new St.Label({ text: 'System Profile', style_class: 'ucc-section-title' }));
        this._profileListBox = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-chooser-list',
            x_expand: true,
        });
        box.add_child(this._profileListBox);

        // Fan Profile
        this._fanProfileHeader = new St.Label({ text: 'Fan Profile', style_class: 'ucc-section-title' });
        box.add_child(this._fanProfileHeader);
        this._fanProfileListBox = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-chooser-list',
            x_expand: true,
        });
        box.add_child(this._fanProfileListBox);

        // Keyboard Profile
        this._kbProfileHeader = new St.Label({ text: 'Keyboard Profile', style_class: 'ucc-section-title' });
        box.add_child(this._kbProfileHeader);
        this._kbProfileListBox = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-chooser-list',
            x_expand: true,
        });
        box.add_child(this._kbProfileListBox);

        this._tabs['profile'] = scroll;
    }

    // Hardware tab

    _buildHardwareTab() {
        const box = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-tab-content',
            x_expand: true,
        });

        // Fn Lock toggle
        const fnRow = new St.BoxLayout({ style_class: 'ucc-hw-row', x_expand: true });
        fnRow.add_child(new St.Label({
            text: 'Fn Lock',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        }));
        this._fnLockSwitch = new St.Button({
            style_class: 'ucc-toggle',
            toggle_mode: true,
            can_focus: true,
            accessible_name: 'Fn Lock',
            label: 'OFF',
        });
        this._fnLockSwitch.connect('clicked', async () => {
            const val = this._fnLockSwitch.checked;
            const prev = this._state.fnLock;
            const generation = this._connectionGeneration;
            const seq = (this._fnLockReqSeq = (this._fnLockReqSeq ?? 0) + 1);
            this._beginWrite('fnLock');
            let ok = false;
            try {
                ok = await this._client.setFnLock(val);
            } finally {
                this._endWrite('fnLock', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration || seq !== this._fnLockReqSeq) return;
            const resolved = ok ? val : prev;
            this._state.fnLock = resolved;
            this._fnLockSwitch.checked = resolved;
            this._fnLockSwitch.label = resolved ? 'ON' : 'OFF';
            if (!ok) this._pollSlowState();
        });
        fnRow.add_child(this._fnLockSwitch);
        box.add_child(fnRow);

        // Webcam toggle
        const camRow = new St.BoxLayout({ style_class: 'ucc-hw-row', x_expand: true });
        camRow.add_child(new St.Label({
            text: 'Webcam',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        }));
        this._webcamSwitch = new St.Button({
            style_class: 'ucc-toggle',
            toggle_mode: true,
            can_focus: true,
            accessible_name: 'Webcam',
            label: 'OFF',
        });
        this._webcamSwitch.connect('clicked', async () => {
            const val = this._webcamSwitch.checked;
            const prev = this._state.webcamEnabled;
            const generation = this._connectionGeneration;
            const seq = (this._webcamReqSeq = (this._webcamReqSeq ?? 0) + 1);
            this._beginWrite('webcam');
            let ok = false;
            try {
                ok = await this._client.setWebcamEnabled(val);
            } finally {
                this._endWrite('webcam', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration || seq !== this._webcamReqSeq) return;
            const resolved = ok ? val : prev;
            this._state.webcamEnabled = resolved;
            this._webcamSwitch.checked = resolved;
            this._webcamSwitch.label = resolved ? 'ON' : 'OFF';
            if (!ok) this._pollSlowState();
        });
        camRow.add_child(this._webcamSwitch);
        box.add_child(camRow);

        // Display Brightness slider
        box.add_child(new St.Label({ text: 'Display Brightness', style_class: 'ucc-section-title' }));
        const brightnessRow = new St.BoxLayout({ style_class: 'ucc-hw-row', x_expand: true });
        this._brightnessSlider = new Slider.Slider(0.5);
        this._brightnessSlider.x_expand = true;
        this._brightnessSlider.connect('notify::value', async () => {
            if (this._updatingControls) return;
            const val = Math.round(this._brightnessSlider.value * 100);
            if (val === this._lastBrightnessSent) return;
            this._lastBrightnessSent = val;
            const generation = this._connectionGeneration;
            const seq = (this._brightnessReqSeq = (this._brightnessReqSeq ?? 0) + 1);
            this._brightnessValueLabel.text = `${val}%`;
            this._beginWrite('brightness');
            let ok = false;
            try {
                ok = await this._client.setDisplayBrightness(val);
            } finally {
                this._endWrite('brightness', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration || seq !== this._brightnessReqSeq) return;
            if (ok) {
                this._state.displayBrightness = val;
            } else {
                const prev = this._state.displayBrightness;
                this._lastBrightnessSent = prev;
                if (prev >= 0) {
                    this._updatingControls = true;
                    try {
                        this._brightnessSlider.value = prev / 100;
                        this._brightnessValueLabel.text = `${prev}%`;
                    } finally {
                        this._updatingControls = false;
                    }
                } else {
                    this._brightnessValueLabel.text = '—';
                }
                this._pollSlowState();
            }
        });
        this._brightnessValueLabel = new St.Label({
            text: '50%',
            style_class: 'ucc-slider-value',
            y_align: Clutter.ActorAlign.CENTER,
        });
        brightnessRow.add_child(this._brightnessSlider);
        brightnessRow.add_child(this._brightnessValueLabel);
        box.add_child(brightnessRow);

        // Open Control Center button
        const openBtn = new St.Button({
            label: 'Open Control Center',
            style_class: 'ucc-open-btn',
            can_focus: true,
            x_expand: true,
        });
        openBtn.connect('clicked', () => {
            const app = Shell.AppSystem.get_default().lookup_app('ucc-gui.desktop');
            // Shell can focus an existing Wayland window using the user action.
            // The GUI also enforces one instance for other launch paths.
            if (app) {
                app.activate();
            } else {
                try {
                    GLib.spawn_command_line_async('/usr/bin/env ucc-gui');
                } catch (e) {
                    console.error('[UCC] Failed to launch ucc-gui:', e);
                }
            }
            this.menu.close();
        });
        box.add_child(openBtn);

        this._tabs['hardware'] = box;
    }

    // Water Cooler tab

    _buildWaterCoolerTab() {
        const box = new St.BoxLayout({
            ...boxOrientationProps(true),
            style_class: 'ucc-tab-content',
            x_expand: true,
        });

        // Enable toggle
        const enRow = new St.BoxLayout({ style_class: 'ucc-hw-row', x_expand: true });
        enRow.add_child(new St.Label({
            text: 'Water Cooler',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        }));
        this._wcEnableSwitch = new St.Button({
            style_class: 'ucc-toggle',
            toggle_mode: true,
            can_focus: true,
            accessible_name: 'Water Cooler',
            label: 'OFF',
        });
        this._wcEnableSwitch.connect('clicked', async () => {
            const val = this._wcEnableSwitch.checked;
            const prev = this._state.wcEnabled;
            const generation = this._connectionGeneration;
            const seq = (this._wcEnableReqSeq = (this._wcEnableReqSeq ?? 0) + 1);
            this._beginWrite('wcEnable');
            let ok = false;
            try {
                ok = await this._client.enableWaterCooler(val);
            } finally {
                this._endWrite('wcEnable', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration || seq !== this._wcEnableReqSeq) return;
            const resolved = ok ? val : prev;
            this._state.wcEnabled = resolved;
            this._wcEnableSwitch.checked = resolved;
            this._wcEnableSwitch.label = resolved ? 'ON' : 'OFF';
            if (!ok) this._pollSlowState();
        });
        enRow.add_child(this._wcEnableSwitch);
        box.add_child(enRow);

        // Fan speed slider
        box.add_child(new St.Label({ text: 'Fan Speed', style_class: 'ucc-section-title' }));
        const fanRow = new St.BoxLayout({ style_class: 'ucc-hw-row', x_expand: true });
        this._wcFanSlider = new Slider.Slider(0.5);
        this._wcFanSlider.x_expand = true;
        this._wcFanSlider.connect('notify::value', async () => {
            if (this._updatingControls) return;
            const val = Math.round(this._wcFanSlider.value * 100);
            if (val === this._lastWcFanSent) return;
            this._lastWcFanSent = val;
            const generation = this._connectionGeneration;
            const seq = (this._wcFanReqSeq = (this._wcFanReqSeq ?? 0) + 1);
            this._wcFanValueLabel.text = `${val}%`;
            this._beginWrite('wcFan');
            let ok = false;
            try {
                ok = await this._client.setWaterCoolerFanSpeed(val);
            } finally {
                this._endWrite('wcFan', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration || seq !== this._wcFanReqSeq) return;
            if (ok) {
                this._state.wcFanPercent = val;
            } else {
                const prev = this._state.wcFanPercent;
                this._lastWcFanSent = prev;
                this._updatingControls = true;
                try {
                    this._wcFanSlider.value = prev / 100;
                    this._wcFanValueLabel.text = `${prev}%`;
                } finally {
                    this._updatingControls = false;
                }
                this._pollSlowState();
            }
        });
        this._wcFanValueLabel = new St.Label({
            text: '50%',
            style_class: 'ucc-slider-value',
            y_align: Clutter.ActorAlign.CENTER,
        });
        fanRow.add_child(this._wcFanSlider);
        fanRow.add_child(this._wcFanValueLabel);
        box.add_child(fanRow);

        // Pump voltage combo
        // PumpVoltage enum: V11=0, V12=1(reserved), V7=2, V8=3, Off=4
        // Ordered as Off / 7V / 8V / 11V to match KDE applet
        box.add_child(new St.Label({ text: 'Pump Voltage', style_class: 'ucc-section-title' }));
        this._pumpVoltageBox = new St.BoxLayout({
            ...boxOrientationProps(false),
            style_class: 'ucc-combo-row',
            x_expand: true,
        });
        const voltageOptions = [
            [4, 'Off'],  [2, '7 V'],  [3, '8 V'],  [0, '11 V'],
        ];
        this._pumpVoltageButtons = [];
        for (const [code, label] of voltageOptions) {
            const btn = new St.Button({
                label,
                style_class: 'ucc-combo-btn',
                toggle_mode: true,
                can_focus: true,
                x_expand: true,
            });
            btn._voltageCode = code;
            btn.connect('clicked', async () => {
                const prev = this._state.wcPumpVoltageCode;
                const generation = this._connectionGeneration;
                const seq = (this._wcPumpReqSeq = (this._wcPumpReqSeq ?? 0) + 1);
                this._beginWrite('wcPump');
                let ok = false;
                try {
                    ok = await this._client.setWaterCoolerPumpVoltage(code);
                } finally {
                    this._endWrite('wcPump', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration || seq !== this._wcPumpReqSeq) return;
                this._state.wcPumpVoltageCode = ok ? code : prev;
                this._updatePumpVoltageUI();
                if (!ok) this._pollSlowState();
            });
            this._pumpVoltageBox.add_child(btn);
            this._pumpVoltageButtons.push(btn);
        }
        box.add_child(this._pumpVoltageBox);

        // LED toggle
        const ledRow = new St.BoxLayout({ style_class: 'ucc-hw-row', x_expand: true });
        ledRow.add_child(new St.Label({
            text: 'LED',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        }));
        this._wcLedSwitch = new St.Button({
            style_class: 'ucc-toggle',
            toggle_mode: true,
            can_focus: true,
            accessible_name: 'Water Cooler LED',
            label: 'OFF',
        });
        this._wcLedSwitch.connect('clicked', async () => {
            const val = this._wcLedSwitch.checked;
            const prev = this._state.wcLedEnabled;
            const generation = this._connectionGeneration;
            const seq = (this._wcLedReqSeq = (this._wcLedReqSeq ?? 0) + 1);
            const ok = val
                ? await this._client.setWaterCoolerLEDColor(
                    this._state.wcLedR, this._state.wcLedG,
                    this._state.wcLedB, this._state.wcLedMode,
                )
                : await this._client.turnOffWaterCoolerLED();
            if (this._destroyed || generation !== this._connectionGeneration || seq !== this._wcLedReqSeq) return;
            const resolved = ok ? val : prev;
            this._state.wcLedEnabled = resolved;
            this._wcLedSwitch.checked = resolved;
            this._wcLedSwitch.label = resolved ? 'ON' : 'OFF';
            if (!ok) this._pollSlowState();
        });
        ledRow.add_child(this._wcLedSwitch);
        box.add_child(ledRow);

        this._updatePumpVoltageUI();
        this._updateWaterCoolerControlsEnabled();
        this._tabs['watercooler'] = box;
    }

    // Profile UI rebuild (radio-dot ornament style, like GNOME Power Mode)

    /** Build a single chooser row with a radio-dot icon for the active item. */
    _makeChooserRow(name, isActive, onActivate) {
        const content = new St.BoxLayout({
            x_expand: true,
            style: 'spacing: 8px;',
        });
        // Use GNOME Shell's own ornament-dot icons for a native look
        const dot = new St.Icon({
            icon_name: isActive ? 'radio-checked-symbolic' : 'radio-symbolic',
            style_class: 'ucc-chooser-dot',
            icon_size: 16,
            y_align: Clutter.ActorAlign.CENTER,
        });
        const label = new St.Label({
            text: name,
            style_class: 'ucc-chooser-label',
            y_align: Clutter.ActorAlign.CENTER,
            x_expand: true,
        });
        content.add_child(dot);
        content.add_child(label);
        const row = new St.Button({
            style_class: isActive ? 'ucc-chooser-row ucc-chooser-active' : 'ucc-chooser-row',
            can_focus: true,
            x_expand: true,
            reactive: true,
            track_hover: true,
            child: content,
        });
        row.connect('clicked', () => {
            onActivate();
        });
        return row;
    }

    _rebuildProfileButtons() {
        this._profileListBox.destroy_all_children();

        const s = this._state;
        for (let i = 0; i < s.profileIds.length; i++) {
            const id = s.profileIds[i];
            const name = s.profileNames[i] ?? id;
            const isActive = id === s.activeProfileId;
            const row = this._makeChooserRow(name, isActive, async () => {
                const generation = this._connectionGeneration;
                const seq = (this._profileReqSeq = (this._profileReqSeq ?? 0) + 1);
                this._beginWrite('profile');
                let ok = false;
                try {
                    ok = await this._client.setActiveProfile(id);
                } finally {
                    this._endWrite('profile', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration || seq !== this._profileReqSeq) return;
                if (ok) {
                    s.activeProfileId = id;
                    s.activeProfileName = name;
                    this._rebuildProfileButtons();
                }
                this._pollSlowState(); // refresh fan/keyboard sub-profiles (or reconcile on failure)
            });
            this._profileListBox.add_child(row);
        }
    }

    _rebuildFanProfileButtons() {
        this._fanProfileListBox.destroy_all_children();

        const s = this._state;
        // Hide section if no fan profiles
        this._fanProfileHeader.visible = s.fanProfileIds.length > 0;
        this._fanProfileListBox.visible = s.fanProfileIds.length > 0;

        for (let i = 0; i < s.fanProfileIds.length; i++) {
            const id = s.fanProfileIds[i];
            const name = s.fanProfileNames[i] ?? id;
            const isActive = id === s.activeProfileFanId;
            const row = this._makeChooserRow(name, isActive, async () => {
                const prev = s.activeProfileFanId;
                const generation = this._connectionGeneration;
                const seq = (this._fanProfileReqSeq = (this._fanProfileReqSeq ?? 0) + 1);
                this._beginWrite('fanProfile');
                let ok = false;
                try {
                    ok = await this._applyFanProfile(id, seq);
                } finally {
                    this._endWrite('fanProfile', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration || seq !== this._fanProfileReqSeq) return;
                s.activeProfileFanId = ok ? id : prev;
                this._rebuildFanProfileButtons();
                if (!ok) this._pollSlowState();
            });
            this._fanProfileListBox.add_child(row);
        }
    }

    _rebuildKeyboardProfileButtons() {
        this._kbProfileListBox.destroy_all_children();

        const s = this._state;
        // Hide section if no keyboard profiles
        this._kbProfileHeader.visible = s.keyboardProfileIds.length > 0;
        this._kbProfileListBox.visible = s.keyboardProfileIds.length > 0;

        for (let i = 0; i < s.keyboardProfileIds.length; i++) {
            const id = s.keyboardProfileIds[i];
            const name = s.keyboardProfileNames[i] ?? id;
            const isActive = id === s.activeKeyboardProfileId;
            const row = this._makeChooserRow(name, isActive, async () => {
                const generation = this._connectionGeneration;
                const seq = (this._kbProfileReqSeq = (this._kbProfileReqSeq ?? 0) + 1);
                this._beginWrite('kbProfile');
                let ok = false;
                try {
                    ok = await this._applyKeyboardProfile(id);
                } finally {
                    this._endWrite('kbProfile', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration || seq !== this._kbProfileReqSeq) return;
                if (ok) {
                    s.activeKeyboardProfileId = id;
                    this._rebuildKeyboardProfileButtons();
                } else {
                    this._pollSlowState();
                }
            });
            this._kbProfileListBox.add_child(row);
        }
    }

    async _applyFanProfile(fanProfileId, seq = this._fanProfileReqSeq) {
        const generation = this._connectionGeneration;
        const raw = await this._client.getFanProfile(fanProfileId);
        if (!raw || this._destroyed || generation !== this._connectionGeneration ||
            (seq !== undefined && seq !== this._fanProfileReqSeq)) return false;
        try {
            const src = JSON.parse(raw);
            const dst = { fanProfileId };
            if (src.tableCPU)            dst.cpu            = src.tableCPU;
            if (src.tableGPU)            dst.gpu            = src.tableGPU;
            if (src.tablePump)           dst.pump           = src.tablePump;
            if (src.tableWaterCoolerFan) dst.waterCoolerFan = src.tableWaterCoolerFan;
            return Boolean(await this._client.applyFanProfiles(JSON.stringify(dst)));
        } catch {
            return false;
        }
    }

    async _applyKeyboardProfile(kbProfileId) {
        const s = this._state;
        const idx = s.keyboardProfileIds.indexOf(kbProfileId);
        if (idx < 0) return false;
        const profileData = s.keyboardProfilesData[idx];
        if (!profileData) return false;
        const json = profileData.json;
        if (!json) return false;
        let payload = null;
        try {
            const parsed = typeof json === 'string'
                ? JSON.parse(json)
                : (Array.isArray(json) ? [...json] : {...json});
            if (Array.isArray(parsed)) {
                payload = JSON.stringify({
                    keyboardProfileId: kbProfileId,
                    states: parsed,
                });
            } else if (parsed && typeof parsed === 'object') {
                parsed.keyboardProfileId = kbProfileId;
                payload = JSON.stringify(parsed);
            }
        } catch {
            payload = typeof json === 'string' ? json : JSON.stringify(json);
        }
        if (!payload) return false;
        return Boolean(await this._client.setKeyboardBacklight(payload));
    }

    _updatePumpVoltageUI() {
        for (const btn of this._pumpVoltageButtons) {
            btn.checked = (btn._voltageCode === this._state.wcPumpVoltageCode);
        }
    }

    // Connection UI

    _updateConnectionUI() {
        const c = this._state.connected;
        const nextText = c ? 'Connected' : 'Disconnected';
        const nextStyle = c
            ? 'ucc-conn-label ucc-connected'
            : 'ucc-conn-label ucc-disconnected';
        const nextIcon = c ? 'ucc-tray' : 'dialog-warning-symbolic';
        setLabelText(this._connLabel, nextText);
        if (this._connLabel.style_class !== nextStyle) {
            this._connLabel.style_class = nextStyle;
        }
        if (this._icon.icon_name !== nextIcon) {
            this._icon.icon_name = nextIcon;
        }
    }

    // Data loading

    _beginWrite(key) {
        this._inFlightWrites?.set(key, (this._inFlightWrites?.get(key) ?? 0) + 1);
    }

    _endWrite(key, generation) {
        if (generation !== this._connectionGeneration) return;
        const next = (this._inFlightWrites?.get(key) ?? 0) - 1;
        if (next > 0) this._inFlightWrites?.set(key, next);
        else this._inFlightWrites?.delete(key);
    }

    // One outstanding read batch per category; never block the Shell main loop.
    async _readState(key, read, apply) {
        if (this._destroyed || !this._client.connected || this._pendingReads.has(key)) return;
        const token = {generation: this._connectionGeneration};
        this._pendingReads.set(key, token);
        try {
            const values = await read();
            if (this._destroyed || !this._client.connected ||
                token.generation !== this._connectionGeneration) return;
            this._updatingControls = true;
            try { apply(values); }
            finally { this._updatingControls = false; }
        } catch (error) {
            if (!this._destroyed) console.error('[UCC] Asynchronous refresh failed:', error);
        } finally {
            const isCurrentToken = this._pendingReads.get(key) === token;
            if (isCurrentToken) this._pendingReads.delete(key);
            if (isCurrentToken && key === 'slow' && this._slowPollQueued &&
                !this._destroyed && this._client.connected && this.menu?.isOpen) {
                this._slowPollQueued = false;
                this._pollSlowState();
            }
            if (isCurrentToken && key === 'profiles' && this._profilesReloadQueued &&
                !this._destroyed && this._client.connected && this.menu?.isOpen) {
                this._profilesReloadQueued = false;
                this._loadProfiles();
            }
        }
    }

    _loadCapabilities() {
        return this._readState('capabilities', () => Promise.all([
            this._client.isDeviceSupported(),
            this._client.getWaterCoolerSupported(),
            this._client.getSystemInfoJSON()
        ]), ([supported, wc, sysInfoRaw]) => {
            if (supported === null) return;
            this._capabilitiesLoaded = !supported || (wc !== null && sysInfoRaw !== null);
            if (!supported) {
                console.log('[UCC] Device not supported — hiding indicator');
                this._stopTimers();
                this.menu?.close();
                this.visible = false;
                return;
            }
            if (!this.visible) {
                this.visible = true;
            }

            if (wc !== null && wc !== this._state.waterCoolerSupported) {
                this._state.waterCoolerSupported = wc;
                this._wcMetricsBox.visible = wc;
                // Show/hide water cooler tab
                if (wc) {
                    if (!this._tabButtons['watercooler']) {
                        this._addTab('watercooler', 'Water Cooler');
                    } else {
                        this._tabButtons['watercooler'].visible = true;
                    }
                } else if (this._tabButtons['watercooler']) {
                    this._tabButtons['watercooler'].visible = false;
                    if (this._activeTab === 'watercooler') {
                        this._selectTab('dashboard');
                    }
                }
            }

            if (sysInfoRaw) {
                try {
                    const si = JSON.parse(sysInfoRaw);
                    this._state.laptopModel = si.laptopModel ?? '';
                    this._state.cpuModel    = si.cpuModel    ?? '';
                    // prefer dGPU model, fall back to iGPU
                    this._state.gpuModel    = si.dGpuModel   || si.iGpuModel || '';
                    this._updateSystemInfoLabels();
                } catch { /* ignore */ }
            }
        });
    }

    _loadProfiles() {
        if (this._pendingReads.has('profiles')) {
            if (!this._destroyed && this._client.connected) {
                this._profilesReloadQueued = true;
            }
            return Promise.resolve();
        }
        this._profilesReloadQueued = false;
        const startProfileSeq = this._profileReqSeq ?? 0;
        const startFanProfileSeq = this._fanProfileReqSeq ?? 0;
        const startKbProfileSeq = this._kbProfileReqSeq ?? 0;
        return this._readState('profiles', () => {
            this._uccrcCancellable?.cancel();
            const cancellable = new Gio.Cancellable();
            this._uccrcCancellable = cancellable;
            return Promise.all([
                this._client.getDefaultProfilesJSON(),
                this._client.getCustomProfilesJSON(),
                this._client.getActiveProfileJSON(),
                this._client.getFanProfileNames(),
                this._client.getCustomFanProfiles(),
                this._client.getCustomKeyboardProfiles(),
                this._readUccrcAsync(cancellable),
            ]);
        }, ([rawDef, rawCust, ap, fpRaw, rawFanCust, rawKbCust, uccrcContents]) => {
            const hasProfiles = rawDef !== null && rawCust !== null;
            const hasFans = fpRaw !== null && rawFanCust !== null;
            const hasKb = rawKbCust !== null;
            if (!hasProfiles && !hasFans && !hasKb && ap === null) {
                this._profilesLoaded = false;
                return;
            }
            this._profilesLoaded = hasProfiles && hasFans && hasKb;
            const s = this._state;

            // Parse uccrc once - QSettings (IniFormat) wraps byte arrays with
            // @ByteArray(...) which GLib.KeyFile returns verbatim.
            // We must use get_value() (raw) instead of get_string() because
            // GLib cannot interpret the @ByteArray encoding.
            let uccrcKf = null;
            if (uccrcContents && uccrcContents.length > 0) {
                try {
                    const kf = new GLib.KeyFile();
                    kf.load_from_bytes(new GLib.Bytes(uccrcContents), GLib.KeyFileFlags.NONE);
                    uccrcKf = kf;
                } catch { /* ignore malformed uccrc */ }
            }

            const prevProfileIds = s.profileIds;
            const prevProfileNames = s.profileNames;
            const prevActiveProfileId = s.activeProfileId;
            const prevFanIds = s.fanProfileIds;
            const prevFanNames = s.fanProfileNames;
            const prevActiveFanId = s.activeProfileFanId;
            const prevKbIds = s.keyboardProfileIds;
            const prevKbNames = s.keyboardProfileNames;
            const prevActiveKbId = s.activeKeyboardProfileId;

            if (hasProfiles) {
                const names = [], ids = [];
                if (rawDef) {
                    try {
                        for (const p of JSON.parse(rawDef)) {
                            if (p.id) { ids.push(p.id); names.push(p.name ?? p.id); }
                        }
                    } catch { /* ignore */ }
                }
                if (rawCust) {
                    try {
                        for (const p of JSON.parse(rawCust)) {
                            if (p.id && !ids.includes(p.id)) {
                                ids.push(p.id); names.push(p.name ?? p.id);
                            }
                        }
                    } catch { /* ignore */ }
                }
                if (uccrcKf) {
                    try {
                        const cp = unwrapQByteArray(uccrcKf.get_value('General', 'customProfiles'));
                        if (cp) {
                            for (const p of JSON.parse(cp)) {
                                if (p.id && !ids.includes(p.id)) {
                                    ids.push(p.id); names.push(p.name ?? p.id);
                                }
                            }
                        }
                    } catch { /* ignore parse errors */ }
                }
                s.profileNames = names;
                s.profileIds = ids;
            }

            // Active profile (parse once and reuse for keyboard profile resolution below)
            let activeProfileObj = null;
            if (ap) {
                try {
                    activeProfileObj = JSON.parse(ap);
                    if (startProfileSeq === (this._profileReqSeq ?? 0) &&
                        !(this._inFlightWrites?.get('profile') > 0)) {
                        s.activeProfileId = activeProfileObj.id ?? '';
                        s.activeProfileName = activeProfileObj.name ?? '';
                        const oldAutoControl = s.wcAutoControl;
                        s.wcAutoControl = activeProfileObj.fan?.autoControlWC ?? true;
                        if (oldAutoControl !== s.wcAutoControl) {
                            this._updateWaterCoolerControlsEnabled();
                        }
                    }
                    if (startFanProfileSeq === (this._fanProfileReqSeq ?? 0) &&
                        !(this._inFlightWrites?.get('fanProfile') > 0)) {
                        s.activeProfileFanId = activeProfileObj.fan?.fanProfile ?? '';
                    }
                } catch { /* ignore */ }
            }

            // Fan profiles
            if (hasFans) {
                const fanNames = [], fanIds = [];
                if (fpRaw) {
                    try {
                        for (const p of JSON.parse(fpRaw)) {
                            if (p.id) { fanIds.push(p.id); fanNames.push(p.name ?? p.id); }
                        }
                    } catch { /* ignore */ }
                }
                if (rawFanCust) {
                    try {
                        for (const p of JSON.parse(rawFanCust)) {
                            if (p.id && !fanIds.includes(p.id)) {
                                fanIds.push(p.id); fanNames.push(p.name ?? p.id);
                            }
                        }
                    } catch { /* ignore */ }
                }
                if (uccrcKf) {
                    try {
                        const cfp = unwrapQByteArray(uccrcKf.get_value('General', 'customFanProfiles'));
                        if (cfp) {
                            for (const p of JSON.parse(cfp)) {
                                if (p.id && !fanIds.includes(p.id)) {
                                    fanIds.push(p.id); fanNames.push(p.name ?? p.id);
                                }
                            }
                        }
                    } catch { /* ignore */ }
                }
                s.fanProfileNames = fanNames;
                s.fanProfileIds = fanIds;
            }

            // Keyboard profiles
            if (hasKb) {
                const kbNames = [], kbIds = [], kbData = [];
                if (rawKbCust) {
                    try {
                        for (const p of JSON.parse(rawKbCust)) {
                            if (p.id) {
                                kbIds.push(p.id);
                                kbNames.push(p.name ?? p.id);
                                kbData.push(p);
                            }
                        }
                    } catch { /* ignore */ }
                }
                if (uccrcKf) {
                    try {
                        const ckp = unwrapQByteArray(uccrcKf.get_value('General', 'customKeyboardProfiles'));
                        if (ckp) {
                            for (const p of JSON.parse(ckp)) {
                                if (p.id && !kbIds.includes(p.id)) {
                                    kbIds.push(p.id);
                                    kbNames.push(p.name ?? p.id);
                                    kbData.push(p);
                                }
                            }
                        }
                    } catch { /* ignore */ }
                }
                s.keyboardProfileNames = kbNames;
                s.keyboardProfileIds = kbIds;
                s.keyboardProfilesData = kbData;
            }

            // Extract active keyboard profile from the parsed active profile JSON
            if (activeProfileObj &&
                startKbProfileSeq === (this._kbProfileReqSeq ?? 0) &&
                !(this._inFlightWrites?.get('kbProfile') > 0)) {
                const kbRef = activeProfileObj.selectedKeyboardProfile ?? '';
                // Resolve: may be a UUID or a display name
                s.activeKeyboardProfileId = this._resolveKeyboardProfileId(kbRef);
            }

            const firstBuild = !this._profileButtonsBuilt;
            this._profileButtonsBuilt = true;
            if (firstBuild || s.activeProfileId !== prevActiveProfileId ||
                !arraysEqual(s.profileIds, prevProfileIds) ||
                !arraysEqual(s.profileNames, prevProfileNames)) {
                this._rebuildProfileButtons();
            }
            if (firstBuild || s.activeProfileFanId !== prevActiveFanId ||
                !arraysEqual(s.fanProfileIds, prevFanIds) ||
                !arraysEqual(s.fanProfileNames, prevFanNames)) {
                this._rebuildFanProfileButtons();
            }
            if (firstBuild || s.activeKeyboardProfileId !== prevActiveKbId ||
                !arraysEqual(s.keyboardProfileIds, prevKbIds) ||
                !arraysEqual(s.keyboardProfileNames, prevKbNames)) {
                this._rebuildKeyboardProfileButtons();
            }
        });
    }

    /** Resolve a keyboard profile reference (UUID or display name) to its canonical UUID. */
    _resolveKeyboardProfileId(ref) {
        if (!ref) return '';
        const s = this._state;
        // If it's already a known ID, use as-is
        if (s.keyboardProfileIds.includes(ref)) return ref;
        // Otherwise look up by name
        const idx = s.keyboardProfileNames.indexOf(ref);
        return idx >= 0 ? s.keyboardProfileIds[idx] : ref;
    }

    // Polling

    _startFastTimer() {
        if (!this._fastTimerId) {
            this._fastTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 1500, () => {
                if (this.menu.isOpen && (!this._activeTab || this._activeTab === 'dashboard')) this._pollMetrics();
                return GLib.SOURCE_CONTINUE;
            });
        }
    }

    _stopFastTimer() {
        if (this._fastTimerId) { GLib.source_remove(this._fastTimerId); this._fastTimerId = 0; }
    }

    _startTimers() {
        if (!this._activeTab || this._activeTab === 'dashboard') {
            this._startFastTimer();
        }
        if (!this._slowTimerId) {
            this._slowTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 5000, () => {
                if (this.menu.isOpen) this._pollSlowState();
                return GLib.SOURCE_CONTINUE;
            });
        }
    }

    _stopTimers() {
        this._stopFastTimer();
        if (this._slowTimerId) { GLib.source_remove(this._slowTimerId); this._slowTimerId = 0; }
    }

    _pollMetrics() {
        const wcSupported = this._state.waterCoolerSupported !== false;
        const hasCombinedGpu = 'getGpuMetrics' in this._client && typeof this._client.getGpuMetrics === 'function';
        return this._readState('metrics', () => Promise.all([
            this._client.getCpuTemperature(),
            this._client.getCpuFrequency(),
            this._client.getCpuPower(),
            this._client.getFanSpeedRPM(),
            this._client.getGpuFanSpeedRPM(),
            this._client.getFanSpeedPercent(),
            this._client.getGpuFanSpeedPercent(),
            wcSupported ? this._client.getWaterCoolerFanSpeed() : Promise.resolve(-1),
            wcSupported ? this._client.getWaterCoolerPumpLevel() : Promise.resolve(-1),
            ...(hasCombinedGpu
                ? [this._client.getGpuMetrics()]
                : [
                    this._client.getGpuTemperature(),
                    this._client.getGpuFrequency(),
                    this._client.getGpuPower(),
                ]),
        ]), ([cpuTemp, cpuFreq, cpuPower, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct, wcFanSpeed, wcPumpLevel, gpuOrTemp, gpuFreqVal, gpuPowerVal]) => {
            const { gpuTemp, gpuFreq, gpuPower } = hasCombinedGpu
                ? (gpuOrTemp ?? { gpuTemp: -1, gpuFreq: -1, gpuPower: -1 })
                : { gpuTemp: gpuOrTemp, gpuFreq: gpuFreqVal, gpuPower: gpuPowerVal };
            Object.assign(this._state, {cpuTemp, gpuTemp, cpuFreq, gpuFreq, cpuPower, gpuPower, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct, wcFanSpeed, wcPumpLevel});
            this._updateDashboard();
        });
    }

    _pollSlowState() {
        if (!this._capabilitiesLoaded) this._loadCapabilities();
        if (!this._profilesLoaded) this._loadProfiles();
        if (this._pendingReads.has('slow')) {
            if (!this._destroyed && this._client.connected) {
                this._slowPollQueued = true;
            }
            return Promise.resolve();
        }
        this._slowPollQueued = false;
        const startProfileSeq = this._profileReqSeq ?? 0;
        const startFanProfileSeq = this._fanProfileReqSeq ?? 0;
        const startKbProfileSeq = this._kbProfileReqSeq ?? 0;
        const startWebcamSeq = this._webcamReqSeq ?? 0;
        const startFnLockSeq = this._fnLockReqSeq ?? 0;
        const startBrightnessSeq = this._brightnessReqSeq ?? 0;
        const startWcEnableSeq = this._wcEnableReqSeq ?? 0;
        const startWcFanSeq = this._wcFanReqSeq ?? 0;
        const startWcPumpSeq = this._wcPumpReqSeq ?? 0;
        const wcSupported = this._state.waterCoolerSupported !== false;
        const hardwareVisible = !this._activeTab || this._activeTab === 'hardware';
        const profileVisible = !this._activeTab || this._activeTab === 'profile';
        const wcVisible = wcSupported && (!this._activeTab || this._activeTab === 'watercooler');
        const needActiveProfile = profileVisible || wcVisible;
        return this._readState('slow', () => Promise.all([
            needActiveProfile ? this._client.getActiveProfileJSON() : Promise.resolve(null),
            this._client.getPowerState(),
            hardwareVisible ? this._client.getWebcamEnabled() : Promise.resolve(null),
            hardwareVisible ? this._client.getFnLock() : Promise.resolve(null),
            hardwareVisible ? this._client.getDisplayBrightness() : Promise.resolve(null),
            wcVisible ? this._client.isWaterCoolerEnabled() : Promise.resolve(null),
            wcVisible ? this._client.getWaterCoolerConnected() : Promise.resolve(null),
            wcVisible ? this._client.getWaterCoolerFanSpeed() : Promise.resolve(null),
            wcVisible ? this._client.getWaterCoolerPumpLevel() : Promise.resolve(null),
        ]), ([ap, ps, webcam, fn, br, wcEn, wcConn, wcFan, wcPump]) => {
            const s = this._state;

            // Active profile and sub-profiles (compare independently so post-switch refreshes always apply)
            if (ap) {
                try {
                    const obj = JSON.parse(ap);
                    const newId = obj.id ?? '';
                    const nextFanId = obj.fan?.fanProfile ?? '';
                    const nextKbId = this._resolveKeyboardProfileId(obj.selectedKeyboardProfile ?? '');
                    if (startProfileSeq === (this._profileReqSeq ?? 0) &&
                        !(this._inFlightWrites?.get('profile') > 0)) {
                        if (newId !== s.activeProfileId) {
                            s.activeProfileId = newId;
                            s.activeProfileName = obj.name ?? '';
                            this._rebuildProfileButtons();
                        }
                        const oldAutoControl = s.wcAutoControl;
                        s.wcAutoControl = obj.fan?.autoControlWC ?? true;
                        if (oldAutoControl !== s.wcAutoControl) {
                            this._updateWaterCoolerControlsEnabled();
                        }
                    }
                    if (startFanProfileSeq === (this._fanProfileReqSeq ?? 0) &&
                        !(this._inFlightWrites?.get('fanProfile') > 0) &&
                        nextFanId !== s.activeProfileFanId) {
                        s.activeProfileFanId = nextFanId;
                        this._rebuildFanProfileButtons();
                    }
                    if (startKbProfileSeq === (this._kbProfileReqSeq ?? 0) &&
                        !(this._inFlightWrites?.get('kbProfile') > 0) &&
                        nextKbId !== s.activeKeyboardProfileId) {
                        s.activeKeyboardProfileId = nextKbId;
                        this._rebuildKeyboardProfileButtons();
                    }
                } catch { /* ignore */ }
            }

            // Power state & water cooler connection
            if (ps && ps !== s.powerState) {
                s.powerState = ps;
                this._powerLabel.text = mapPowerState(ps);
            }
            if (wcConn !== null) {
                const nextWcConnected = Boolean(wcConn);
                if (nextWcConnected !== s.wcConnected) {
                    s.wcConnected = nextWcConnected;
                    this._updateWaterCoolerControlsEnabled();
                }
            }

            // Hardware toggles
            if (webcam !== null &&
                startWebcamSeq === (this._webcamReqSeq ?? 0) &&
                !(this._inFlightWrites?.get('webcam') > 0) &&
                (webcam !== s.webcamEnabled ||
                 (this._webcamSwitch && this._webcamSwitch.checked !== webcam))) {
                s.webcamEnabled = webcam;
                if (this._webcamSwitch) {
                    this._webcamSwitch.checked = webcam;
                    this._webcamSwitch.label = webcam ? 'ON' : 'OFF';
                }
            }

            if (fn !== null &&
                startFnLockSeq === (this._fnLockReqSeq ?? 0) &&
                !(this._inFlightWrites?.get('fnLock') > 0) &&
                (fn !== s.fnLock ||
                 (this._fnLockSwitch && this._fnLockSwitch.checked !== fn))) {
                s.fnLock = fn;
                if (this._fnLockSwitch) {
                    this._fnLockSwitch.checked = fn;
                    this._fnLockSwitch.label = fn ? 'ON' : 'OFF';
                }
            }

            if (br !== null &&
                startBrightnessSeq === (this._brightnessReqSeq ?? 0) &&
                !(this._inFlightWrites?.get('brightness') > 0)) {
                if (br >= 0) {
                    if (this._brightnessSlider) {
                        if (!this._brightnessSlider.reactive) this._brightnessSlider.reactive = true;
                        if (this._brightnessSlider.can_focus !== true) this._brightnessSlider.can_focus = true;
                        if (this._brightnessSlider.opacity !== 255) this._brightnessSlider.opacity = 255;
                    }
                    const sliderVal = this._brightnessSlider ? Math.round(this._brightnessSlider.value * 100) : br;
                    if (br !== s.displayBrightness || sliderVal !== br) {
                        s.displayBrightness = br;
                        this._lastBrightnessSent = br;
                        if (this._brightnessSlider) this._brightnessSlider.value = br / 100;
                        setLabelText(this._brightnessValueLabel, `${br}%`);
                    }
                } else {
                    s.displayBrightness = -1;
                    if (this._brightnessSlider) {
                        if (this._brightnessSlider.reactive) this._brightnessSlider.reactive = false;
                        if (this._brightnessSlider.can_focus !== false) this._brightnessSlider.can_focus = false;
                        if (this._brightnessSlider.opacity !== 128) this._brightnessSlider.opacity = 128;
                    }
                    setLabelText(this._brightnessValueLabel, '—');
                }
            }

            // Water cooler
            if (s.waterCoolerSupported) {
                if (wcEn !== null &&
                    startWcEnableSeq === (this._wcEnableReqSeq ?? 0) &&
                    !(this._inFlightWrites?.get('wcEnable') > 0) &&
                    (wcEn !== s.wcEnabled ||
                     (this._wcEnableSwitch && this._wcEnableSwitch.checked !== wcEn))) {
                    s.wcEnabled = wcEn;
                    if (this._wcEnableSwitch) {
                        this._wcEnableSwitch.checked = wcEn;
                        this._wcEnableSwitch.label = wcEn ? 'ON' : 'OFF';
                    }
                }
                if (wcFan !== null && wcFan >= 0 &&
                    startWcFanSeq === (this._wcFanReqSeq ?? 0) &&
                    !(this._inFlightWrites?.get('wcFan') > 0)) {
                    const clamped = Math.max(0, Math.min(100, Math.round(wcFan)));
                    const sliderVal = this._wcFanSlider ? Math.round(this._wcFanSlider.value * 100) : clamped;
                    if (clamped !== s.wcFanPercent || sliderVal !== clamped) {
                        s.wcFanPercent = clamped;
                        this._lastWcFanSent = clamped;
                        if (this._wcFanSlider) this._wcFanSlider.value = clamped / 100;
                        setLabelText(this._wcFanValueLabel, `${clamped}%`);
                    }
                }
                if (wcPump !== null && wcPump >= 0 && wcPump < PUMP_LABELS.length &&
                    startWcPumpSeq === (this._wcPumpReqSeq ?? 0) &&
                    !(this._inFlightWrites?.get('wcPump') > 0)) {
                    s.wcPumpVoltageCode = wcPump;
                    if (this._pumpVoltageButtons) this._updatePumpVoltageUI();
                }
            }
        });
    }

    // Dashboard update

    _updateDashboard() {
        const s = this._state;
        const fmt = (v, unit) => v >= 0 ? `${Math.round(v)} ${unit}` : '—';
        const fmtF = (v, unit) => v >= 0 ? `${v.toFixed(1)} ${unit}` : '—';

        setLabelText(this._lCpuTemp.valueLabel, fmt(s.cpuTemp, '°C'));
        setLabelText(this._lGpuTemp.valueLabel, fmt(s.gpuTemp, '°C'));
        setLabelText(this._lCpuFreq.valueLabel, fmt(s.cpuFreq, 'MHz'));
        setLabelText(this._lGpuFreq.valueLabel, fmt(s.gpuFreq, 'MHz'));
        setLabelText(this._lCpuPower.valueLabel, fmtF(s.cpuPower, 'W'));
        setLabelText(this._lGpuPower.valueLabel, fmtF(s.gpuPower, 'W'));
        setLabelText(
            this._lCpuFan.valueLabel,
            s.cpuFanRPM >= 0
                ? (s.cpuFanPct >= 0 ? `${s.cpuFanRPM} RPM (${s.cpuFanPct}%)` : `${s.cpuFanRPM} RPM`)
                : (s.cpuFanPct >= 0 ? `${s.cpuFanPct}%` : '—'),
        );
        setLabelText(
            this._lGpuFan.valueLabel,
            s.gpuFanRPM >= 0
                ? (s.gpuFanPct >= 0 ? `${s.gpuFanRPM} RPM (${s.gpuFanPct}%)` : `${s.gpuFanRPM} RPM`)
                : (s.gpuFanPct >= 0 ? `${s.gpuFanPct}%` : '—'),
        );

        if (s.waterCoolerSupported) {
            setLabelText(this._lWcFan.valueLabel, fmt(s.wcFanSpeed, '%'));
            // Display pump level as human-readable label (matches KDE applet)
            setLabelText(
                this._lWcPump.valueLabel,
                (s.wcPumpLevel >= 0 && s.wcPumpLevel < PUMP_LABELS.length)
                    ? PUMP_LABELS[s.wcPumpLevel]
                    : '—',
            );
        }
    }

    _updateSystemInfoLabels() {
        const s = this._state;

        // Laptop model title
        if (this._sysModelLabel) {
            setLabelText(this._sysModelLabel, s.laptopModel);
            const showModel = s.laptopModel.length > 0;
            if (this._sysModelLabel.visible !== showModel) {
                this._sysModelLabel.visible = showModel;
            }
        }

        // CPU section title
        setLabelText(this._cpuTitleLabel, s.cpuModel || 'CPU');

        // GPU section title
        setLabelText(this._gpuTitleLabel, s.gpuModel || 'GPU');
    }

    _resetDisconnectedMetrics() {
        Object.assign(this._state, {
            cpuTemp: -1, gpuTemp: -1,
            cpuFreq: -1, gpuFreq: -1,
            cpuPower: -1, gpuPower: -1,
            cpuFanRPM: -1, gpuFanRPM: -1,
            cpuFanPct: -1, gpuFanPct: -1,
            wcFanSpeed: -1, wcPumpLevel: -1,
            wcConnected: false,
            powerState: '',
        });
        if (this._powerLabel) this._powerLabel.text = '';
        this._updatingControls = true;
        try {
            const s = this._state;
            if (this._webcamSwitch) {
                this._webcamSwitch.checked = Boolean(s.webcamEnabled);
                this._webcamSwitch.label = s.webcamEnabled ? 'ON' : 'OFF';
            }
            if (this._fnLockSwitch) {
                this._fnLockSwitch.checked = Boolean(s.fnLock);
                this._fnLockSwitch.label = s.fnLock ? 'ON' : 'OFF';
            }
            if (this._brightnessSlider && s.displayBrightness >= 0) {
                this._brightnessSlider.value = s.displayBrightness / 100;
                setLabelText(this._brightnessValueLabel, `${s.displayBrightness}%`);
            }
            if (this._wcEnableSwitch) {
                this._wcEnableSwitch.checked = Boolean(s.wcEnabled);
                this._wcEnableSwitch.label = s.wcEnabled ? 'ON' : 'OFF';
            }
            if (this._wcLedSwitch) {
                this._wcLedSwitch.checked = Boolean(s.wcLedEnabled);
                this._wcLedSwitch.label = s.wcLedEnabled ? 'ON' : 'OFF';
            }
            if (this._wcFanSlider && typeof s.wcFanPercent === 'number') {
                this._wcFanSlider.value = s.wcFanPercent / 100;
                setLabelText(this._wcFanValueLabel, `${s.wcFanPercent}%`);
            }
            if (this._pumpVoltageButtons) this._updatePumpVoltageUI();
        } finally {
            this._updatingControls = false;
        }
        this._updateDashboard();
        this._updateWaterCoolerControlsEnabled();
    }

    // Lifecycle

    // Water cooler control enable/disable (matches KDE wcConnected logic)

    _updateWaterCoolerControlsEnabled() {
        const enabled = Boolean(this._state.wcConnected && !this._state.wcAutoControl);
        const wcConnected = Boolean(this._state.wcConnected);
        const manualOpacity = enabled ? 255 : 128;
        const wcOpacity = wcConnected ? 255 : 128;

        // Fan slider & pump voltage buttons: require wcConnected AND !autoControl
        if (this._wcFanSlider) {
            if (this._wcFanSlider.reactive !== enabled) this._wcFanSlider.reactive = enabled;
            if (this._wcFanSlider.can_focus !== enabled) this._wcFanSlider.can_focus = enabled;
            if (this._wcFanSlider.opacity !== manualOpacity) this._wcFanSlider.opacity = manualOpacity;
        }
        for (const btn of (this._pumpVoltageButtons ?? [])) {
            if (btn.reactive !== enabled) btn.reactive = enabled;
            if (btn.can_focus !== enabled) btn.can_focus = enabled;
            if (btn.opacity !== manualOpacity) btn.opacity = manualOpacity;
        }

        // LED toggle: requires wcConnected (enable toggle stays active)
        if (this._wcLedSwitch) {
            if (this._wcLedSwitch.reactive !== wcConnected) this._wcLedSwitch.reactive = wcConnected;
            if (this._wcLedSwitch.can_focus !== wcConnected) this._wcLedSwitch.can_focus = wcConnected;
            if (this._wcLedSwitch.opacity !== wcOpacity) this._wcLedSwitch.opacity = wcOpacity;
        }
    }

    // uccrc file monitor

    _startUccrcMonitor() {
        try {
            const file = Gio.File.new_for_path(this._uccrcPath);
            // Monitor the parent directory - some editors replace the file
            // (delete + create) which breaks a direct file monitor
            const parent = file.get_parent();
            if (!parent) return;

            this._uccrcMonitor = parent.monitor_directory(
                Gio.FileMonitorFlags.WATCH_MOVES, null);

            this._uccrcMonitorChangedId = this._uccrcMonitor.connect('changed', (_monitor, changedFile, otherFile, eventType) => {
                if (this._destroyed) return;
                // React to CREATED / CHANGED / CHANGES_DONE_HINT / DELETED / atomic rename/move for uccrc
                const isTarget = changedFile?.get_basename() === 'uccrc' ||
                    otherFile?.get_basename() === 'uccrc';
                if (!isTarget) return;
                if (eventType !== Gio.FileMonitorEvent.CHANGES_DONE_HINT &&
                    eventType !== Gio.FileMonitorEvent.CREATED &&
                    eventType !== Gio.FileMonitorEvent.CHANGED &&
                    eventType !== Gio.FileMonitorEvent.DELETED &&
                    eventType !== Gio.FileMonitorEvent.RENAMED &&
                    eventType !== Gio.FileMonitorEvent.MOVED_IN &&
                    eventType !== Gio.FileMonitorEvent.MOVED_OUT &&
                    eventType !== Gio.FileMonitorEvent.MOVED) return;

                // Debounce: delay reload slightly (some editors do delete + create)
                if (this._uccrcReloadId) {
                    GLib.source_remove(this._uccrcReloadId);
                }
                this._uccrcReloadId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500, () => {
                    this._uccrcReloadId = 0;
                    if (this._destroyed) return GLib.SOURCE_REMOVE;
                    this._profilesLoaded = false;
                    if (!this.menu?.isOpen) {
                        return GLib.SOURCE_REMOVE;
                    }
                    if (this._pendingReads.has('profiles')) {
                        if (this._client.connected) {
                            this._profilesReloadQueued = true;
                        }
                        return GLib.SOURCE_REMOVE;
                    }
                    console.log('[UCC] uccrc changed, reloading profiles…');
                    this._loadProfiles();
                    return GLib.SOURCE_REMOVE;
                });
            });
        } catch (e) {
            console.error('[UCC] Failed to start uccrc monitor:', e);
        }
    }

    _stopUccrcMonitor() {
        if (this._uccrcReloadId) {
            GLib.source_remove(this._uccrcReloadId);
            this._uccrcReloadId = 0;
        }
        if (this._uccrcMonitor) {
            if (this._uccrcMonitorChangedId) {
                this._uccrcMonitor.disconnect(this._uccrcMonitorChangedId);
                this._uccrcMonitorChangedId = 0;
            }
            this._uccrcMonitor.cancel();
            this._uccrcMonitor = null;
        }
    }

    _readUccrcAsync(cancellable) {
        const uccrc = this._uccrcPath ?? GLib.build_filenamev([GLib.get_user_config_dir(), 'uccrc']);
        const file = Gio.File.new_for_path(uccrc);
        return new Promise(resolve => {
            try {
                file.load_contents_async(cancellable, (src, res) => {
                    if (this._uccrcCancellable === cancellable) this._uccrcCancellable = null;
                    try {
                        const [ok, contents] = src.load_contents_finish(res);
                        resolve(ok && contents && contents.length > 0 ? contents : null);
                    } catch (e) {
                        if (e?.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.NOT_FOUND) ||
                            e?.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED)) {
                            resolve(null);
                            return;
                        }
                        console.warn('[UCC] Failed to read uccrc:', e);
                        resolve(null);
                    }
                });
            } catch (e) {
                if (this._uccrcCancellable === cancellable) this._uccrcCancellable = null;
                if (!e?.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.NOT_FOUND) &&
                    !e?.matches?.(Gio.IOErrorEnum, Gio.IOErrorEnum.CANCELLED)) {
                    console.warn('[UCC] Failed to start uccrc read:', e);
                }
                resolve(null);
            }
        });
    }

    _cleanup() {
        if (this._destroyed) return;
        this._destroyed = true;
        this._connectionGeneration++;
        this._uccrcCancellable?.cancel();
        this._uccrcCancellable = null;
        this._pendingReads.clear();
        this._inFlightWrites?.clear();
        this._slowPollQueued = false;
        this._profilesReloadQueued = false;
        if (this._menuOpenChangedId && this.menu) {
            this.menu.disconnect(this._menuOpenChangedId);
            this._menuOpenChangedId = 0;
        }
        this._stopTimers();
        this._stopUccrcMonitor();
        this._client?.destroy();
        const activeTab = this._contentBin?.get_child?.() ?? null;
        if (this._tabs) {
            for (const tab of Object.values(this._tabs)) {
                if (tab && tab !== activeTab) {
                    tab.destroy();
                }
            }
            this._tabs = {};
        }
    }

    destroy() {
        if (this._destroyed) return;
        this._cleanup();
        super.destroy();
    }
});  // end GObject.registerClass

// Extension entry point

export default class UccExtension extends Extension {
    enable() {
        this._indicator = new UccIndicator();
        Main.panel.addToStatusArea(this.uuid, this._indicator);
    }

    disable() {
        this._indicator?.destroy();
        this._indicator = null;
    }
}
