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
const MAX_CAPABILITY_RETRIES = 6;
const CAPABILITY_RETRY_MS = 5000;

function parseJsonArray(raw) {
    if (typeof raw !== 'string' || raw.trim().length === 0) return null;
    try {
        const parsed = JSON.parse(raw);
        return Array.isArray(parsed) ? parsed : null;
    } catch {
        return null;
    }
}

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

// Indicator

const UccIndicator = GObject.registerClass(
class UccIndicator extends PanelMenu.Button {

    _init() {
        super._init(0.5, 'UCC');
        this._destroyed = false;
        this._connectionGeneration = 0;
        this._pendingReads = new Map();
        this._inFlightWrites = new Map();
        this._committedWriteSeqs = new Map();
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
        this._capRetryTimerId = 0;
        this._capRetryCount = 0;

        // Build the popup UI
        this._buildPopup();
        this._menuOpenChangedId = this.menu.connect('open-state-changed', (_menu, open) => {
            if (open && !this._destroyed && this.visible) {
                if (this._state.connected) {
                    this._startTimers();
                    if (this._activeTab === 'profile') {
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
            this._pendingReads.clear();
            this._inFlightWrites?.clear();
            this._committedWriteSeqs?.clear();
            this._stopCapRetryTimer();
            this._capRetryCount = 0;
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
                    if (this._activeTab === 'profile') this._loadProfiles();
                    if (!this._activeTab || this._activeTab === 'dashboard') this._pollMetrics();
                    this._pollSlowState();
                }
            } else {
                this._stopTimers();
                this._resetDisconnectedMetrics();
            }
        });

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
            this._fnLockSwitch.label = val ? 'ON' : 'OFF';
            const generation = this._connectionGeneration;
            const seq = (this._fnLockReqSeq = (this._fnLockReqSeq ?? 0) + 1);
            this._beginWrite('fnLock');
            let ok = false;
            let drained = false;
            try {
                ok = await this._client.setFnLock(val);
            } finally {
                drained = this._endWrite('fnLock', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration) return;
            if (ok && this._recordCommittedWrite('fnLock', seq)) {
                this._state.fnLock = val;
            }
            if (seq !== this._fnLockReqSeq) {
                if (drained) this._pollSlowState();
                return;
            }
            const resolved = Boolean(this._state.fnLock);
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
            this._webcamSwitch.label = val ? 'ON' : 'OFF';
            const generation = this._connectionGeneration;
            const seq = (this._webcamReqSeq = (this._webcamReqSeq ?? 0) + 1);
            this._beginWrite('webcam');
            let ok = false;
            let drained = false;
            try {
                ok = await this._client.setWebcamEnabled(val);
            } finally {
                drained = this._endWrite('webcam', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration) return;
            if (ok && this._recordCommittedWrite('webcam', seq)) {
                this._state.webcamEnabled = val;
            }
            if (seq !== this._webcamReqSeq) {
                if (drained) this._pollSlowState();
                return;
            }
            const resolved = Boolean(this._state.webcamEnabled);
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
            let drained = false;
            try {
                ok = await this._client.setDisplayBrightness(val);
            } finally {
                drained = this._endWrite('brightness', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration) return;
            if (ok && this._recordCommittedWrite('brightness', seq)) {
                this._state.displayBrightness = val;
            }
            if (seq !== this._brightnessReqSeq) {
                if (drained) this._pollSlowState();
                return;
            }
            if (!ok) {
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
                    if (typeof Gio !== 'undefined' && Gio.Subprocess) {
                        Gio.Subprocess.new(['ucc-gui'], Gio.SubprocessFlags.NONE);
                    } else if (typeof GLib !== 'undefined' && GLib.spawn_command_line_async) {
                        GLib.spawn_command_line_async('/usr/bin/env ucc-gui');
                    }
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
            this._wcEnableSwitch.label = val ? 'ON' : 'OFF';
            const generation = this._connectionGeneration;
            const seq = (this._wcEnableReqSeq = (this._wcEnableReqSeq ?? 0) + 1);
            this._beginWrite('wcEnable');
            let ok = false;
            let drained = false;
            try {
                ok = await this._client.enableWaterCooler(val);
            } finally {
                drained = this._endWrite('wcEnable', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration) return;
            if (ok && this._recordCommittedWrite('wcEnable', seq)) {
                this._state.wcEnabled = val;
            }
            if (seq !== this._wcEnableReqSeq) {
                if (drained) this._pollSlowState();
                return;
            }
            const resolved = Boolean(this._state.wcEnabled);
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
            let drained = false;
            try {
                ok = await this._client.setWaterCoolerFanSpeed(val);
            } finally {
                drained = this._endWrite('wcFan', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration) return;
            if (ok && this._recordCommittedWrite('wcFan', seq)) {
                this._state.wcFanPercent = val;
            }
            if (seq !== this._wcFanReqSeq) {
                if (drained) this._pollSlowState();
                return;
            }
            if (!ok) {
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
                for (const b of this._pumpVoltageButtons) {
                    b.checked = (b._voltageCode === code);
                }
                const generation = this._connectionGeneration;
                const seq = (this._wcPumpReqSeq = (this._wcPumpReqSeq ?? 0) + 1);
                this._beginWrite('wcPump');
                let ok = false;
                let drained = false;
                try {
                    ok = await this._client.setWaterCoolerPumpVoltage(code);
                } finally {
                    drained = this._endWrite('wcPump', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration) return;
                if (ok && this._recordCommittedWrite('wcPump', seq)) {
                    this._state.wcPumpVoltageCode = code;
                }
                if (seq !== this._wcPumpReqSeq) {
                    if (drained) this._pollSlowState();
                    return;
                }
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
            this._wcLedSwitch.label = val ? 'ON' : 'OFF';
            const generation = this._connectionGeneration;
            const seq = (this._wcLedReqSeq = (this._wcLedReqSeq ?? 0) + 1);
            this._beginWrite('wcLed');
            let ok = false;
            let drained = false;
            try {
                ok = val
                    ? await this._client.setWaterCoolerLEDColor(
                        this._state.wcLedR, this._state.wcLedG,
                        this._state.wcLedB, this._state.wcLedMode,
                    )
                    : await this._client.turnOffWaterCoolerLED();
            } finally {
                drained = this._endWrite('wcLed', generation);
            }
            if (this._destroyed || generation !== this._connectionGeneration) return;
            if (ok && this._recordCommittedWrite('wcLed', seq)) {
                this._state.wcLedEnabled = val;
            }
            if (seq !== this._wcLedReqSeq) {
                if (drained) this._pollSlowState();
                return;
            }
            const resolved = Boolean(this._state.wcLedEnabled);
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
                let drained = false;
                try {
                    ok = await this._client.setActiveProfile(id);
                } finally {
                    drained = this._endWrite('profile', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration) return;
                if (ok && this._recordCommittedWrite('profile', seq)) {
                    s.activeProfileId = id;
                    s.activeProfileName = name;
                }
                if (seq !== this._profileReqSeq) {
                    if (drained) this._pollSlowState();
                    return;
                }
                this._rebuildProfileButtons();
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
                const generation = this._connectionGeneration;
                const seq = (this._fanProfileReqSeq = (this._fanProfileReqSeq ?? 0) + 1);
                this._beginWrite('fanProfile');
                let ok = false;
                let drained = false;
                try {
                    ok = await this._applyFanProfile(id, seq);
                } finally {
                    drained = this._endWrite('fanProfile', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration) return;
                if (ok && this._recordCommittedWrite('fanProfile', seq)) {
                    s.activeProfileFanId = id;
                }
                if (seq !== this._fanProfileReqSeq) {
                    if (drained) {
                        this._rebuildFanProfileButtons();
                        this._pollSlowState();
                    }
                    return;
                }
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
                let drained = false;
                try {
                    ok = await this._applyKeyboardProfile(id);
                } finally {
                    drained = this._endWrite('kbProfile', generation);
                }
                if (this._destroyed || generation !== this._connectionGeneration) return;
                if (ok && this._recordCommittedWrite('kbProfile', seq)) {
                    s.activeKeyboardProfileId = id;
                }
                if (seq !== this._kbProfileReqSeq) {
                    if (drained) {
                        this._rebuildKeyboardProfileButtons();
                        this._pollSlowState();
                    }
                    return;
                }
                this._rebuildKeyboardProfileButtons();
                if (!ok) this._pollSlowState();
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
            if (!src || typeof src !== 'object' || Array.isArray(src)) return false;
            const dst = { fanProfileId };
            if (src.tableCPU !== undefined && src.tableCPU !== null) {
                if (!Array.isArray(src.tableCPU)) return false;
                dst.cpu = src.tableCPU;
            }
            if (src.tableGPU !== undefined && src.tableGPU !== null) {
                if (!Array.isArray(src.tableGPU)) return false;
                dst.gpu = src.tableGPU;
            }
            if (src.tablePump !== undefined && src.tablePump !== null) {
                if (!Array.isArray(src.tablePump)) return false;
                for (const point of src.tablePump) {
                    const speed = point?.speed;
                    if (!Number.isInteger(speed) || speed < 0 || speed > 3)
                        return false;
                }
                dst.pump = src.tablePump;
            }
            if (src.tableWaterCoolerFan !== undefined && src.tableWaterCoolerFan !== null) {
                if (!Array.isArray(src.tableWaterCoolerFan)) return false;
                dst.waterCoolerFan = src.tableWaterCoolerFan;
            }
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
            return false;
        }
        if (!payload || this._destroyed) return false;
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
        if (generation !== this._connectionGeneration) return false;
        const next = (this._inFlightWrites?.get(key) ?? 0) - 1;
        if (next > 0) {
            this._inFlightWrites?.set(key, next);
            return false;
        }
        this._inFlightWrites?.delete(key);
        return true;
    }

    _recordCommittedWrite(key, seq) {
        if (!this._committedWriteSeqs) this._committedWriteSeqs = new Map();
        const prev = this._committedWriteSeqs.get(key) ?? 0;
        if (seq > prev) {
            this._committedWriteSeqs.set(key, seq);
            return true;
        }
        return false;
    }

    _isWriteActive(key) {
        return (this._inFlightWrites?.get(key) ?? 0) > 0;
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

    _stopCapRetryTimer() {
        if (this._capRetryTimerId) {
            if (typeof GLib?.source_remove === 'function') {
                GLib.source_remove(this._capRetryTimerId);
            }
            this._capRetryTimerId = 0;
        }
    }

    _scheduleCapabilityRetry() {
        if (this._destroyed || !this._client?.connected || this._capRetryTimerId) return;
        if (typeof GLib?.timeout_add !== 'function') return;
        const generation = this._connectionGeneration;
        this._capRetryTimerId = GLib.timeout_add(GLib.PRIORITY_DEFAULT, CAPABILITY_RETRY_MS, () => {
            this._capRetryTimerId = 0;
            if (!this._destroyed && this._client?.connected &&
                generation === this._connectionGeneration && !this._capabilitiesLoaded) {
                this._loadCapabilities();
            }
            return GLib.SOURCE_REMOVE;
        });
    }

    _loadCapabilities() {
        return this._readState('capabilities', () => Promise.all([
            this._client.isDeviceSupported(),
            this._client.getWaterCoolerSupported(),
            this._client.getSystemInfoJSON(),
            typeof this._client.getCapabilitiesJSON === 'function'
                ? this._client.getCapabilitiesJSON()
                : Promise.resolve(null),
        ]), ([supported, wc, sysInfoRaw, capsRaw]) => {
            if (supported === null) return;
            if (!supported) {
                let hasValidCaps = false;
                if (typeof capsRaw === 'string' && capsRaw.trim().length > 0) {
                    try {
                        const parsed = JSON.parse(capsRaw);
                        hasValidCaps = Boolean(parsed && typeof parsed === 'object' && !Array.isArray(parsed));
                    } catch { /* ignore */ }
                }
                const hasValidSysInfo = typeof sysInfoRaw === 'string' && sysInfoRaw.trim().length > 2;
                const retries = this._capRetryCount ?? 0;
                // Transient Polkit denial (e.g. allow_inactive="no") makes IsDeviceSupported()
                // return false alongside an explicit GetCapabilitiesJSON() D-Bus error (null)
                // and empty sysInfoRaw. Retry a bounded number of times before hiding permanently.
                if (!hasValidCaps && !hasValidSysInfo && retries < MAX_CAPABILITY_RETRIES) {
                    this._capabilitiesLoaded = false;
                    this._capRetryCount = retries + 1;
                    this._scheduleCapabilityRetry();
                    return;
                }
                this._stopCapRetryTimer();
                this._capabilitiesLoaded = true;
                console.log('[UCC] Device not supported — hiding indicator');
                this._stopTimers();
                this.menu?.close();
                this.visible = false;
                return;
            }
            this._stopCapRetryTimer();
            this._capRetryCount = 0;
            this._capabilitiesLoaded = wc !== null && sysInfoRaw !== null;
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
        return this._readState('profiles', () => Promise.all([
            this._client.getDefaultProfilesJSON(),
            this._client.getCustomProfilesJSON(),
            this._client.getActiveProfileJSON(),
            this._client.getFanProfileNames(),
            this._client.getCustomFanProfiles(),
            this._client.getCustomKeyboardProfiles(),
        ]), ([rawDef, rawCust, ap, fpRaw, rawFanCust, rawKbCust]) => {
            const defProfiles = parseJsonArray(rawDef);
            const custProfiles = parseJsonArray(rawCust);
            const defaultFans = parseJsonArray(fpRaw);
            const custFans = parseJsonArray(rawFanCust);
            const custKb = parseJsonArray(rawKbCust);

            const hasProfiles = defProfiles !== null && custProfiles !== null;
            const hasFans = defaultFans !== null && custFans !== null;
            const hasKb = custKb !== null;
            if (!hasProfiles && !hasFans && !hasKb && ap === null) {
                this._profilesLoaded = false;
                return;
            }
            this._profilesLoaded = hasProfiles && hasFans && hasKb;
            const s = this._state;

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
                for (const p of defProfiles) {
                    if (p?.id) { ids.push(p.id); names.push(p.name ?? p.id); }
                }
                for (const p of custProfiles) {
                    if (p?.id && !ids.includes(p.id)) {
                        ids.push(p.id); names.push(p.name ?? p.id);
                    }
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
                for (const p of defaultFans) {
                    if (p?.id) { fanIds.push(p.id); fanNames.push(p.name ?? p.id); }
                }
                for (const p of custFans) {
                    if (p?.id && !fanIds.includes(p.id)) {
                        fanIds.push(p.id); fanNames.push(p.name ?? p.id);
                    }
                }
                s.fanProfileNames = fanNames;
                s.fanProfileIds = fanIds;
            }

            // Keyboard profiles
            if (hasKb) {
                const kbNames = [], kbIds = [], kbData = [];
                for (const p of custKb) {
                    if (p?.id) {
                        kbIds.push(p.id);
                        kbNames.push(p.name ?? p.id);
                        kbData.push(p);
                    }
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
        const hasCombinedFan = 'getFanMetrics' in this._client && typeof this._client.getFanMetrics === 'function';
        const hasCombinedGpu = 'getGpuMetrics' in this._client && typeof this._client.getGpuMetrics === 'function';
        return this._readState('metrics', () => Promise.all([
            this._client.getCpuFrequency(),
            this._client.getCpuPower(),
            wcSupported ? this._client.getWaterCoolerFanSpeed() : Promise.resolve(-1),
            wcSupported ? this._client.getWaterCoolerPumpLevel() : Promise.resolve(-1),
            ...(hasCombinedFan
                ? [this._client.getFanMetrics()]
                : [
                    this._client.getCpuTemperature(),
                    this._client.getFanSpeedRPM(),
                    this._client.getGpuFanSpeedRPM(),
                    this._client.getFanSpeedPercent(),
                    this._client.getGpuFanSpeedPercent(),
                ]),
            ...(hasCombinedGpu
                ? [this._client.getGpuMetrics()]
                : [
                    this._client.getGpuTemperature(),
                    this._client.getGpuFrequency(),
                    this._client.getGpuPower(),
                ]),
        ]), (results) => {
            const [cpuFreq, cpuPower, wcFanSpeed, wcPumpLevel] = results;
            let idx = 4;
            let cpuTemp, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct;
            if (hasCombinedFan) {
                ({ cpuTemp, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct } =
                    results[idx++] ?? { cpuTemp: -1, cpuFanRPM: -1, gpuFanRPM: -1, cpuFanPct: -1, gpuFanPct: -1 });
            } else {
                [cpuTemp, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct] = results.slice(idx, idx + 5);
                idx += 5;
            }
            const { gpuTemp, gpuFreq, gpuPower } = hasCombinedGpu
                ? (results[idx] ?? { gpuTemp: -1, gpuFreq: -1, gpuPower: -1 })
                : { gpuTemp: results[idx], gpuFreq: results[idx + 1], gpuPower: results[idx + 2] };
            Object.assign(this._state, {cpuTemp, gpuTemp, cpuFreq, gpuFreq, cpuPower, gpuPower, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct, wcFanSpeed, wcPumpLevel});
            this._updateDashboard();
        });
    }

    _pollSlowState() {
        if (!this._capabilitiesLoaded) this._loadCapabilities();
        if (!this._profilesLoaded && !this._pendingReads.has('profiles') && this._activeTab === 'profile') this._loadProfiles();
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
        const startWcLedSeq = this._wcLedReqSeq ?? 0;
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
            wcVisible && typeof this._client.getSettingsJSON === 'function'
                ? this._client.getSettingsJSON() : Promise.resolve(null),
        ]), ([ap, ps, webcam, fn, br, wcEn, wcConn, wcFan, wcPump, settingsRaw]) => {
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
                if (settingsRaw &&
                    startWcLedSeq === (this._wcLedReqSeq ?? 0) &&
                    !this._isWriteActive('wcLed')) {
                    try {
                        const settings = JSON.parse(settingsRaw);
                        const led = settings?.waterCoolerLed;
                        if (led && typeof led === 'object' && !Array.isArray(led)) {
                            const validByte = v => Number.isInteger(v) && v >= 0 && v <= 255;
                            const validMode = v => Number.isInteger(v) && v >= 0 && v <= 3;
                            if (led.off === true) {
                                s.wcLedEnabled = false;
                                if (validByte(led.red) && validByte(led.green) && validByte(led.blue)) {
                                    s.wcLedR = led.red;
                                    s.wcLedG = led.green;
                                    s.wcLedB = led.blue;
                                }
                                if (validMode(led.ledMode)) {
                                    s.wcLedMode = led.ledMode;
                                }
                            } else if (validByte(led.red) && validByte(led.green) &&
                                       validByte(led.blue) && validMode(led.ledMode)) {
                                s.wcLedR = led.red;
                                s.wcLedG = led.green;
                                s.wcLedB = led.blue;
                                s.wcLedMode = led.ledMode;
                                s.wcLedEnabled = true;
                            }
                        }
                    } catch { /* ignore */ }
                }
                if (startWcLedSeq === (this._wcLedReqSeq ?? 0) &&
                    !this._isWriteActive('wcLed') &&
                    this._wcLedSwitch &&
                    this._wcLedSwitch.checked !== Boolean(s.wcLedEnabled)) {
                    const ledEnabled = Boolean(s.wcLedEnabled);
                    this._wcLedSwitch.checked = ledEnabled;
                    this._wcLedSwitch.label = ledEnabled ? 'ON' : 'OFF';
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

    _cleanup() {
        if (this._destroyed) return;
        this._destroyed = true;
        this._connectionGeneration++;
        this._pendingReads.clear();
        this._inFlightWrites?.clear();
        this._committedWriteSeqs?.clear();
        this._stopCapRetryTimer();
        this._slowPollQueued = false;
        this._profilesReloadQueued = false;
        if (this._menuOpenChangedId && this.menu) {
            this.menu.disconnect(this._menuOpenChangedId);
            this._menuOpenChangedId = 0;
        }
        this._stopTimers();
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

    _onDestroy() {
        this._cleanup();
        super._onDestroy?.();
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
