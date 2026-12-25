// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

/**
 * D-Bus client for the uccd daemon.
 *
 * Mirrors the functionality of libucc-dbus/UccdClient but in pure GJS/Gio.
 * All calls go to the system bus: com.uniwill.uccd /com/uniwill/uccd.
 */

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';

const DEFAULT_BUS_NAME = 'com.uniwill.uccd';
const OBJECT_PATH = '/com/uniwill/uccd';
const IFACE_NAME  = 'com.uniwill.uccd';
// Read-only queries must accommodate uccd's UID lookup (4 s) + Polkit (5 s) budget
// (aligned with ucc-cli's 12 s timeout and DBUS_API.md).
const READ_TIMEOUT_MS = 12000;
const WRITE_TIMEOUT_MS = 35000;
const MAX_CONCURRENT_READS = 4;
const MAX_QUEUED_READS = 128;

function parseEnvBool(raw) {
    if (typeof raw !== 'string') return null;
    const v = raw.trim().toLowerCase();
    if (v === '1' || v === 'true' || v === 'yes' || v === 'on') return true;
    if (v === '0' || v === 'false' || v === 'no' || v === 'off') return false;
    return null;
}

function resolveDbusTarget() {
    const getenv = typeof GLib?.getenv === 'function' ? name => GLib.getenv(name) : () => null;
    if (parseEnvBool(getenv('UCCD_ALLOW_DBUS_OVERRIDE')) !== true) {
        return {
            busName: DEFAULT_BUS_NAME,
            busType: Gio.BusType.SYSTEM,
        };
    }
    const rawService = getenv('UCCD_DBUS_SERVICE');
    const customService = typeof rawService === 'string' ? rawService.trim() : '';
    const sessionOverride = parseEnvBool(getenv('UCCD_DBUS_SESSION'));
    const useSession = sessionOverride !== null ? sessionOverride : customService.length > 0;
    return {
        busName: customService.length > 0 ? customService : DEFAULT_BUS_NAME,
        busType: useSession ? (Gio.BusType.SESSION ?? Gio.BusType.SYSTEM) : Gio.BusType.SYSTEM,
    };
}

/**
 * Asynchronous D-Bus wrapper; daemon delays must never block GNOME Shell.
 *
 * Connection state is tracked via Gio.bus_watch_name_on_connection().
 */
export class UccdClient {
    constructor() {
        const target = resolveDbusTarget();
        this._busName = target.busName;
        this._busType = target.busType;
        this._bus = null;
        this._connected = false;
        this._destroyed = false;
        this._watchId = 0;
        this._watchGeneration = 0;
        this._busCancellable = new Gio.Cancellable();
        this._cancellable = new Gio.Cancellable();
        this._generation = 0;
        this._pendingReads = new Map();
        this._pendingWrites = new Map();
        this._inFlightReads = 0;
        this._readQueue = [];
        this._drainingReadQueue = false;
    }

    get connected() { return this._connected; }

    /**
     * Start watching the daemon service on the system bus.
     * @param {function(boolean)} cb Invoked with true/false on appear/vanish
     */
    watch(cb) {
        if (this._watchId) {
            Gio.bus_unwatch_name(this._watchId);
            this._watchId = 0;
        }
        const watchGen = ++this._watchGeneration;
        if (this._bus) {
            this._startWatch(cb);
            return;
        }
        const cancellable = this._busCancellable;
        Gio.bus_get(this._busType, cancellable, (_source, asyncResult) => {
            let bus = null;
            try {
                bus = Gio.bus_get_finish(asyncResult);
            } catch (_e) {
                if (!this._destroyed && watchGen === this._watchGeneration) {
                    this._connected = false;
                    cb?.(false);
                }
                return;
            }
            if (this._destroyed || watchGen !== this._watchGeneration ||
                cancellable.is_cancelled()) {
                return;
            }
            this._bus = bus;
            this._startWatch(cb);
        });
    }

    _startWatch(cb) {
        this._watchId = Gio.bus_watch_name_on_connection(
            this._bus, this._busName, Gio.BusNameWatcherFlags.NONE,
            () => {
                if (this._destroyed) return;
                this._cancellable.cancel();
                this._cancellable = new Gio.Cancellable();
                this._generation++;
                this._cancelQueuedReads();
                this._cancelPendingWrites();
                this._connected = true;
                cb?.(true);
            },
            () => {
                if (this._destroyed) return;
                this._connected = false;
                this._generation++;
                this._cancellable.cancel();
                this._cancelQueuedReads();
                this._cancelPendingWrites();
                cb?.(false);
            },
        );
    }

    // Low-level helpers

    _cancelQueuedReads() {
        const queued = this._readQueue.splice(0);
        for (const entry of queued) {
            entry.resolve(null);
        }
    }

    _cancelPendingWrites() {
        for (const state of this._pendingWrites.values()) {
            if (state?.next) {
                state.next.resolve(false);
                state.next = null;
            }
        }
        this._pendingWrites.clear();
    }

    _dispatchRequest(method, args, signature, voidResult, cancellable, generation, resolve, onComplete) {
        const failed = voidResult ? false : null;
        let completed = false;
        const finish = value => {
            if (completed) return;
            completed = true;
            onComplete?.();
            resolve(value);
        };

        if (this._destroyed || !this._connected || !this._bus ||
            generation !== this._generation || cancellable.is_cancelled()) {
            finish(failed);
            return;
        }

        try {
            const params = args !== null
                ? new GLib.Variant(`(${signature})`, args) : null;
            const timeoutMs = voidResult ? WRITE_TIMEOUT_MS : READ_TIMEOUT_MS;
            this._bus.call(
                this._busName, OBJECT_PATH, IFACE_NAME, method, params, null,
                Gio.DBusCallFlags.NO_AUTO_START, timeoutMs, cancellable,
                (connection, asyncResult) => {
                    try {
                        const result = connection.call_finish(asyncResult);
                        if (this._destroyed || !this._connected ||
                            generation !== this._generation ||
                            cancellable.is_cancelled()) {
                            finish(failed);
                            return;
                        }
                        const value = result && result.n_children() > 0
                            ? result.get_child_value(0).recursiveUnpack() : null;
                        finish(voidResult ? value !== false : value);
                    } catch (_e) { finish(failed); }
                },
            );
        } catch (_e) { finish(failed); }
    }

    _startQueuedRead(entry) {
        this._inFlightReads++;
        this._dispatchRequest(
            entry.method, entry.args, entry.signature, false,
            entry.cancellable, entry.generation, entry.resolve,
            () => {
                this._inFlightReads = Math.max(0, this._inFlightReads - 1);
                this._drainReadQueue();
            },
        );
    }

    _drainReadQueue() {
        if (this._drainingReadQueue) return;
        this._drainingReadQueue = true;
        try {
            while (this._inFlightReads < MAX_CONCURRENT_READS && this._readQueue.length > 0) {
                const next = this._readQueue.shift();
                if (this._destroyed || !this._connected || !this._bus ||
                    next.generation !== this._generation || next.cancellable.is_cancelled()) {
                    next.resolve(null);
                    continue;
                }
                this._startQueuedRead(next);
            }
        } finally {
            this._drainingReadQueue = false;
        }
    }

    /** Return a promise; cancellation and daemon disappearance discard stale replies. */
    _request(method, args, signature, voidResult = false) {
        if (!this._connected || !this._bus) return Promise.resolve(voidResult ? false : null);
        const cancellable = this._cancellable;
        const generation = this._generation;
        if (voidResult) {
            return new Promise(resolve => {
                this._dispatchRequest(method, args, signature, true, cancellable, generation, resolve, null);
            });
        }
        return new Promise(resolve => {
            const entry = {method, args, signature, cancellable, generation, resolve};
            if (this._inFlightReads < MAX_CONCURRENT_READS) {
                this._startQueuedRead(entry);
            } else {
                if (this._readQueue.length >= MAX_QUEUED_READS) {
                    const dropped = this._readQueue.shift();
                    if (dropped) dropped.resolve(null);
                }
                this._readQueue.push(entry);
            }
        });
    }

    _call(method, args = null, signature = null) {
        if (args !== null) return this._request(method, args, signature);
        const existing = this._pendingReads.get(method);
        if (existing?.generation === this._generation) return existing.promise;
        const entry = {generation: this._generation};
        entry.promise = this._request(method, args, signature).finally(() => {
            if (this._pendingReads.get(method) === entry) this._pendingReads.delete(method);
        });
        this._pendingReads.set(method, entry);
        return entry.promise;
    }

    _callVoid(method, args = null, signature = null, queueKey = method) {
        // Serialize mutations per queueKey (one active call + at most one latest pending)
        // so rapid clicks or slider drags cannot apply out of order.
        return new Promise(resolve => {
            let state = this._pendingWrites.get(queueKey);
            if (state && state.generation === this._generation) {
                state.next?.resolve(false); // superseded before it reached hardware
                state.next = {method, args, signature, resolve};
                return;
            }
            if (state?.next) {
                state.next.resolve(false);
                state.next = null;
            }
            state = {generation: this._generation, next: {method, args, signature, resolve}};
            this._pendingWrites.set(queueKey, state);
            const drain = async () => {
                while (state.next) {
                    const command = state.next;
                    state.next = null;
                    if (state.generation !== this._generation || !this._connected) {
                        command.resolve(false);
                        break;
                    }
                    command.resolve(await this._request(command.method, command.args, command.signature, true));
                }
                if (this._pendingWrites.get(queueKey) === state) this._pendingWrites.delete(queueKey);
            };
            drain();
        });
    }

    /**
     * Extract a value from fan data maps (GetFanDataCPU / GPU1 / GPU2).
     * Returns null when data is missing or has timestamp==0.
     *
     * The daemon returns a{sv} -> { speed: a{sv}{timestamp:x, data:i},
     * temp: a{sv}{timestamp:x, data:i} }
     */
    _extractFanData(outer, key) {
        if (!outer) return null;
        const inner = outer[key];
        if (!inner) return null;
        // Treat timestamp<=0 as missing/invalid data (daemon not yet populated)
        if (typeof inner.timestamp === 'bigint' ? inner.timestamp <= 0n : inner.timestamp <= 0) {
            return null;
        }
        if (inner.data === null || inner.data === undefined ||
            typeof inner.data === 'boolean' || inner.data === '') {
            return null;
        }
        const v = Number(inner.data);
        return Number.isFinite(v) && v >= 0 ? v : null;
    }

    async _readFanData(method, key) {
        return this._extractFanData(await this._call(method), key);
    }

    /** Parse a JSON-returning D-Bus method into an object, or null on failure. */
    async _readJsonObject(method) {
        const raw = await this._call(method);
        if (!raw) return null;
        try {
            const parsed = JSON.parse(raw);
            return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
        } catch { return null; }
    }

    /** Parse a JSON-returning D-Bus method and extract a numeric key. */
    async _readJsonNum(method, key) {
        const parsed = await this._readJsonObject(method);
        const v = parsed?.[key];
        return Number.isFinite(v) && v >= 0 ? v : null;
    }

    // Monitoring - fast poll (temperatures, frequencies, power, fans)

    async getCpuTemperature() {
        return await this._readFanData('GetFanDataCPU', 'temp') ?? -1;
    }

    async getGpuTemperature() {
        // Prefer dGPU JSON, fall back to iGPU JSON
        return await this._readJsonNum('GetDGpuInfoValuesJSON', 'temp')
            ?? await this._readJsonNum('GetIGpuInfoValuesJSON', 'temp')
            ?? -1;
    }

    async getCpuFrequency() { return await this._call('GetCpuFrequencyMHz') ?? -1; }

    async getGpuFrequency() {
        for (const method of ['GetDGpuInfoValuesJSON', 'GetIGpuInfoValuesJSON']) {
            const parsed = await this._readJsonObject(method);
            if (!parsed) continue;
            for (const key of ['coreFrequency', 'coreFreq']) {
                const v = parsed[key];
                if (Number.isFinite(v) && v >= 0) return v;
            }
        }
        return -1;
    }

    async getGpuMetrics() {
        const dgpu = await this._readJsonObject('GetDGpuInfoValuesJSON');
        const readNum = (obj, ...keys) => {
            if (!obj) return null;
            for (const key of keys) {
                const v = obj[key];
                if (Number.isFinite(v) && v >= 0) return v;
            }
            return null;
        };

        let gpuTemp = readNum(dgpu, 'temp');
        let gpuFreq = readNum(dgpu, 'coreFrequency', 'coreFreq');
        let gpuPower = readNum(dgpu, 'powerDraw');

        if (gpuTemp === null || gpuFreq === null || gpuPower === null) {
            const igpu = await this._readJsonObject('GetIGpuInfoValuesJSON');
            if (gpuTemp === null) gpuTemp = readNum(igpu, 'temp');
            if (gpuFreq === null) gpuFreq = readNum(igpu, 'coreFrequency', 'coreFreq');
            if (gpuPower === null) gpuPower = readNum(igpu, 'powerDraw');
        }

        return {
            gpuTemp: gpuTemp ?? -1,
            gpuFreq: gpuFreq ?? -1,
            gpuPower: gpuPower ?? -1,
        };
    }

    async getCpuPower() {
        return await this._readJsonNum('GetCpuPowerValuesJSON', 'powerDraw') ?? -1;
    }

    async getGpuPower() {
        return await this._readJsonNum('GetDGpuInfoValuesJSON', 'powerDraw')
            ?? await this._readJsonNum('GetIGpuInfoValuesJSON', 'powerDraw')
            ?? -1;
    }

    async getFanMetrics() {
        const [cpu, gpu1, gpu2] = await Promise.all([
            this._call('GetFanDataCPU'),
            this._call('GetFanDataGPU1'),
            this._call('GetFanDataGPU2'),
        ]);
        const cpuTemp = this._extractFanData(cpu, 'temp') ?? -1;
        const cpuFanRPM = this._extractFanData(cpu, 'realRpm')
            ?? this._extractFanData(cpu, 'rpm')
            ?? -1;
        const cpuFanPct = this._extractFanData(cpu, 'speed') ?? -1;
        const g1Rpm = this._extractFanData(gpu1, 'realRpm')
            ?? this._extractFanData(gpu1, 'rpm');
        const g2Rpm = this._extractFanData(gpu2, 'realRpm')
            ?? this._extractFanData(gpu2, 'rpm');
        const gpuFanRPM = (g1Rpm !== null && g2Rpm !== null)
            ? Math.round((g1Rpm + g2Rpm) / 2)
            : (g1Rpm ?? g2Rpm ?? -1);
        const g1Pct = this._extractFanData(gpu1, 'speed');
        const g2Pct = this._extractFanData(gpu2, 'speed');
        const gpuFanPct = (g1Pct !== null && g2Pct !== null)
            ? Math.round((g1Pct + g2Pct) / 2)
            : (g1Pct ?? g2Pct ?? -1);
        return { cpuTemp, cpuFanRPM, gpuFanRPM, cpuFanPct, gpuFanPct };
    }

    async getFanSpeedRPM() {
        const outer = await this._call('GetFanDataCPU');
        return this._extractFanData(outer, 'realRpm')
            ?? this._extractFanData(outer, 'rpm')
            ?? -1;
    }

    async getGpuFanSpeedRPM() {
        const [outer1, outer2] = await Promise.all([
            this._call('GetFanDataGPU1'),
            this._call('GetFanDataGPU2'),
        ]);
        const g1 = this._extractFanData(outer1, 'realRpm')
            ?? this._extractFanData(outer1, 'rpm');
        const g2 = this._extractFanData(outer2, 'realRpm')
            ?? this._extractFanData(outer2, 'rpm');
        if (g1 !== null && g2 !== null) return Math.round((g1 + g2) / 2);
        return g1 ?? g2 ?? -1;
    }

    async getFanSpeedPercent() {
        return await this._readFanData('GetFanDataCPU', 'speed') ?? -1;
    }

    async getGpuFanSpeedPercent() {
        const [g1, g2] = await Promise.all([
            this._readFanData('GetFanDataGPU1', 'speed'),
            this._readFanData('GetFanDataGPU2', 'speed'),
        ]);
        if (g1 !== null && g2 !== null) return Math.round((g1 + g2) / 2);
        return g1 ?? g2 ?? -1;
    }

    async getWaterCoolerFanSpeed()  { return await this._call('GetWaterCoolerFanSpeed')  ?? -1; }
    async getWaterCoolerPumpLevel() { return await this._call('GetWaterCoolerPumpLevel') ?? -1; }

    // Slow poll - profiles, state, hardware toggles

    async getActiveProfileJSON()   { return await this._call('GetActiveProfileJSON'); }
    async getPowerState()          { return await this._call('GetPowerState'); }
    async getDefaultProfilesJSON() { return await this._call('GetDefaultProfilesJSON'); }
    async getCustomProfilesJSON()  { return await this._call('GetCustomProfilesJSON'); }
    async getFanProfileNames()     { return await this._call('GetFanProfileNames'); }

    async getCustomFanProfiles()      { return await this._call('GetCustomFanProfilesJSON'); }
    async getCustomKeyboardProfiles() { return await this._call('GetCustomKeyboardProfilesJSON'); }

    async getWebcamEnabled()      { return await this._call('GetWebcamSWStatus'); }
    async getFnLock()             { return await this._call('GetFnLockStatus'); }
    async getDisplayBrightness()  { return await this._call('GetDisplayBrightness'); }

    async getWaterCoolerSupported()           { return await this._call('GetWaterCoolerSupported'); }
    async getWaterCoolerConnected()           { return await this._call('GetWaterCoolerConnected'); }
    async isWaterCoolerEnabled()              { return await this._call('IsWaterCoolerEnabled'); }
    async isDeviceSupported()                 { return await this._call('IsDeviceSupported'); }
    async getCapabilitiesJSON()               { return await this._call('GetCapabilitiesJSON'); }
    async getSettingsJSON()                   { return await this._call('GetSettingsJSON'); }
    async getSystemInfoJSON()                 { return await this._call('GetSystemInfoJSON'); }

    async getFanProfile(name) { return await this._call('GetFanProfile', [name], 's'); }

    // Setters

    async setActiveProfile(id) {
        return await this._callVoid('SetActiveProfile', [id], 's');
    }

    async applyFanProfiles(json) {
        return await this._callVoid('ApplyFanProfiles', [json], 's');
    }

    async setKeyboardBacklight(json) {
        return await this._callVoid('SetKeyboardBacklightStatesJSON', [json], 's');
    }

    async setWebcamEnabled(v) {
        return await this._callVoid('SetWebcam', [v], 'b');
    }

    async setFnLock(v) {
        return await this._callVoid('SetFnLockStatus', [v], 'b');
    }

    async setDisplayBrightness(v) {
        if (!Number.isInteger(v) || v < 0 || v > 100)
            return false;
        return await this._callVoid('SetDisplayBrightness', [v], 'i');
    }

    async enableWaterCooler(v) {
        return await this._callVoid('EnableWaterCooler', [v], 'b');
    }

    async setWaterCoolerFanSpeed(percent) {
        if (!Number.isInteger(percent) || percent < 0 || percent > 100)
            return false;
        return await this._callVoid('SetWaterCoolerFanSpeed', [percent], 'i');
    }

    async setWaterCoolerPumpVoltage(code) {
        if (code !== 0 && code !== 2 && code !== 3 && code !== 4)
            return false;
        return await this._callVoid('SetWaterCoolerPumpVoltage', [code], 'i');
    }

    async setWaterCoolerLEDColor(r, g, b, mode) {
        if (!Number.isInteger(r) || r < 0 || r > 255 ||
            !Number.isInteger(g) || g < 0 || g > 255 ||
            !Number.isInteger(b) || b < 0 || b > 255 ||
            !Number.isInteger(mode) || mode < 0 || mode > 3)
            return false;
        return await this._callVoid('SetWaterCoolerLEDColor', [r, g, b, mode], 'iiii', 'WaterCoolerLED');
    }

    async turnOffWaterCoolerLED() {
        return await this._callVoid('TurnOffWaterCoolerLED', null, null, 'WaterCoolerLED');
    }

    // Cleanup

    destroy() {
        this._destroyed = true;
        this._watchGeneration++;
        this._generation++;
        this._busCancellable.cancel();
        this._cancellable.cancel();
        this._cancelQueuedReads();
        if (this._watchId) {
            Gio.bus_unwatch_name(this._watchId);
            this._watchId = 0;
        }
        this._cancelPendingWrites();
        this._pendingReads.clear();
        this._bus = null;
        this._connected = false;
    }
}
