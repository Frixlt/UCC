// SPDX-License-Identifier: GPL-3.0-or-later
//! Liquid Cooled Technology (LCT) BLE Water Cooler protocol and state machine.
//!
//! Controls external LCT water coolers (e.g. LCT21001, LCT22002) over Nordic UART Service (NUS).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;

/// Nordic UART Service (NUS) UUIDs
pub const NORDIC_UART_SERVICE_UUID: &str = "6e400001-b5a3-f393-e0a9-e50e24dcca9e";
pub const NORDIC_UART_CHAR_TX: &str = "6e400002-b5a3-f393-e0a9-e50e24dcca9e";
pub const NORDIC_UART_CHAR_RX: &str = "6e400003-b5a3-f393-e0a9-e50e24dcca9e";

/// Timing constants matching C++ implementation
pub const BLE_WRITE_GAP: Duration = Duration::from_millis(80);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const KEEPALIVE_MISS_THRESHOLD: u32 = 3;
pub const FAST_RECONNECT_MAX_FAILURES: u32 = 3;
pub const GATT_CACHE_PURGE_FAILURE_THRESHOLD: u32 = 3;

/// Mandatory liquid-cooler overheat failsafe thresholds (enforced even in `CoolerMode::Manual`).
pub const OVERHEAT_TRIGGER_TEMP_C: i32 = 90;
pub const OVERHEAT_RELEASE_TEMP_C: i32 = 80;

/// Default pump stabilization parameters (4-layer asymmetric EWMA + hysteresis + dwell).
pub const PUMP_TEMP_ALPHA_UP: f64 = 0.35;
pub const PUMP_TEMP_ALPHA_DOWN: f64 = 0.12;
pub const PUMP_STEP_UP_DWELL: Duration = Duration::from_secs(3);
pub const PUMP_STEP_DOWN_HYSTERESIS_C: i32 = 5;
pub const PUMP_STEP_DOWN_DWELL: Duration = Duration::from_secs(15);
pub const PUMP_STOP_HYSTERESIS_C: i32 = 6;
pub const PUMP_STOP_DWELL: Duration = Duration::from_secs(45);
pub const PUMP_EMERGENCY_STEP_UP_TEMP_C: i32 = 85;

/// Protocol command IDs
pub const CMD_RESET: u8 = 0x19;
pub const CMD_FAN: u8 = 0x1b;
pub const CMD_PUMP: u8 = 0x1c;
pub const CMD_RGB: u8 = 0x1e;

pub const PACKET_HEADER: u8 = 0xfe;
pub const PACKET_FOOTER: u8 = 0xef;
pub const PACKET_LEN: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PumpVoltage {
    V11 = 0x00,
    V12 = 0x01, // Note: forbidden on LCT coolers in production
    V7 = 0x02,
    V8 = 0x03,
    Off = 0x04,
}

impl TryFrom<u8> for PumpVoltage {
    type Error = CoolerError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            0x00 => Ok(PumpVoltage::V11),
            0x01 => Err(CoolerError::V12Forbidden),
            0x02 => Ok(PumpVoltage::V7),
            0x03 => Ok(PumpVoltage::V8),
            0x04 => Ok(PumpVoltage::Off),
            _ => Err(CoolerError::InvalidVoltageCode(val)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RgbState {
    Static = 0x00,
    Breathe = 0x01,
    Colorful = 0x02,
    BreatheColor = 0x03,
    Temperature = 0x04,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoolerState {
    Disconnected,
    Discovering,
    Connecting,
    Connected,
    Reconnecting,
    Failed,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CoolerError {
    #[error("Invalid packet length: expected 8 bytes, got {0}")]
    InvalidPacketLength(usize),
    #[error("Invalid packet framing: header=0x{0:02x}, footer=0x{1:02x}")]
    InvalidFraming(u8, u8),
    #[error("Invalid fan speed percentage: {0} (must be 0..=100)")]
    InvalidFanSpeed(u8),
    #[error("V12 voltage is forbidden for this device")]
    V12Forbidden,
    #[error("Invalid pump voltage code: {0}")]
    InvalidVoltageCode(u8),
    #[error("Device not connected")]
    NotConnected,
    #[error("Overheat protection is active; cooling cannot be reduced or disabled")]
    OverheatProtectionActive,
}

/// Pure protocol packet encoder
pub struct CoolerPacketEncoder;

impl CoolerPacketEncoder {
    /// Encode a reset command: `fe 19 00 01 00 00 00 ef`
    pub fn reset() -> [u8; 8] {
        [
            PACKET_HEADER,
            CMD_RESET,
            0x00,
            0x01,
            0x00,
            0x00,
            0x00,
            PACKET_FOOTER,
        ]
    }

    /// Encode fan duty cycle percentage (0..=100)
    pub fn fan_speed(duty_cycle_percent: u8) -> Result<[u8; 8], CoolerError> {
        if duty_cycle_percent > 100 {
            return Err(CoolerError::InvalidFanSpeed(duty_cycle_percent));
        }
        Ok([
            PACKET_HEADER,
            CMD_FAN,
            0x01, // Enable
            duty_cycle_percent,
            0x00,
            0x00,
            0x00,
            PACKET_FOOTER,
        ])
    }

    /// Encode pump voltage
    pub fn pump_voltage(voltage: PumpVoltage) -> Result<[u8; 8], CoolerError> {
        if voltage == PumpVoltage::V12 {
            return Err(CoolerError::V12Forbidden);
        }
        if voltage == PumpVoltage::Off {
            return Ok(Self::turn_off(CMD_PUMP));
        }
        Ok([
            PACKET_HEADER,
            CMD_PUMP,
            0x01, // Enable
            60,   // Fixed duty cycle 60%
            voltage as u8,
            0x00,
            0x00,
            PACKET_FOOTER,
        ])
    }

    /// Encode RGB LED color and effect
    pub fn rgb(red: u8, green: u8, blue: u8, state: RgbState) -> [u8; 8] {
        [
            PACKET_HEADER,
            CMD_RGB,
            0x01, // Enable
            red,
            green,
            blue,
            state as u8,
            PACKET_FOOTER,
        ]
    }

    /// Encode turn off command for a specific subsystem
    pub fn turn_off(cmd: u8) -> [u8; 8] {
        [
            PACKET_HEADER,
            cmd,
            0x00, // Disable
            0x00,
            0x00,
            0x00,
            0x00,
            PACKET_FOOTER,
        ]
    }

    /// Validate and parse an incoming packet
    pub fn validate_packet(raw: &[u8]) -> Result<(), CoolerError> {
        if raw.len() != PACKET_LEN {
            return Err(CoolerError::InvalidPacketLength(raw.len()));
        }
        if raw[0] != PACKET_HEADER || raw[7] != PACKET_FOOTER {
            return Err(CoolerError::InvalidFraming(raw[0], raw[7]));
        }
        Ok(())
    }

    /// Validates an outbound cooler TX packet, enforcing framing, fan duty `<= 100`, and `V12` ban.
    pub fn validate_tx_packet(raw: &[u8]) -> Result<(), CoolerError> {
        Self::validate_packet(raw)?;
        match raw[1] {
            CMD_PUMP if raw[4] == (PumpVoltage::V12 as u8) => Err(CoolerError::V12Forbidden),
            CMD_PUMP if raw[2] != 0x00 && PumpVoltage::try_from(raw[4]).is_err() => {
                Err(CoolerError::InvalidVoltageCode(raw[4]))
            }
            CMD_FAN if raw[3] > 100 => Err(CoolerError::InvalidFanSpeed(raw[3])),
            _ => Ok(()),
        }
    }
}

/// BLE Write rate limiter ensuring at least `BLE_WRITE_GAP` (80 ms) between writes
#[derive(Clone)]
pub struct BleWriteLimiter {
    last_write: Option<Instant>,
    min_gap: Duration,
}

impl Default for BleWriteLimiter {
    fn default() -> Self {
        Self::new(BLE_WRITE_GAP)
    }
}

impl BleWriteLimiter {
    pub fn new(min_gap: Duration) -> Self {
        Self {
            last_write: None,
            min_gap,
        }
    }

    /// Calculates required delay before next write can be sent using monotonic clock.
    pub fn required_delay(&self) -> Duration {
        self.required_delay_at(crate::traits::RealClock::monotonic_now())
    }

    /// Deterministic delay calculation relative to a supplied `now` instant.
    pub fn required_delay_at(&self, now: Instant) -> Duration {
        match self.last_write {
            Some(last) => {
                let elapsed = now.saturating_duration_since(last);
                if elapsed < self.min_gap {
                    self.min_gap - elapsed
                } else {
                    Duration::ZERO
                }
            }
            None => Duration::ZERO,
        }
    }

    /// Record that a write was sent now.
    pub fn record_write(&mut self) {
        self.record_write_at(crate::traits::RealClock::monotonic_now());
    }

    /// Deterministic write timestamp recording for tests.
    pub fn record_write_at(&mut self, now: Instant) {
        self.last_write = Some(now);
    }
}

/// State machine tracking connection health, reconnect backoff, and keepalives
pub struct CoolerStateMachine {
    state: CoolerState,
    consecutive_failures: u32,
    missed_keepalives: u32,
    last_keepalive_sent: Option<Instant>,
}

impl Default for CoolerStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl CoolerStateMachine {
    pub fn new() -> Self {
        Self {
            state: CoolerState::Disconnected,
            consecutive_failures: 0,
            missed_keepalives: 0,
            last_keepalive_sent: None,
        }
    }

    pub fn state(&self) -> CoolerState {
        self.state
    }

    pub fn is_connected(&self) -> bool {
        self.state == CoolerState::Connected
    }

    pub fn on_connected(&mut self) {
        self.state = CoolerState::Connected;
        self.consecutive_failures = 0;
        self.missed_keepalives = 0;
        self.last_keepalive_sent = Some(crate::traits::RealClock::monotonic_now());
    }

    pub fn on_disconnected(&mut self) {
        self.state = CoolerState::Disconnected;
    }

    pub fn on_connection_failure(&mut self) -> bool {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= FAST_RECONNECT_MAX_FAILURES {
            self.state = CoolerState::Failed;
            true // Trigger full scan / cache purge
        } else {
            self.state = CoolerState::Reconnecting;
            false
        }
    }

    pub fn should_send_keepalive(&self) -> bool {
        if self.state != CoolerState::Connected {
            return false;
        }
        match self.last_keepalive_sent {
            Some(last) => {
                crate::traits::RealClock::monotonic_now().saturating_duration_since(last)
                    >= KEEPALIVE_INTERVAL
            }
            None => true,
        }
    }

    pub fn on_keepalive_sent(&mut self) {
        self.last_keepalive_sent = Some(crate::traits::RealClock::monotonic_now());
    }

    pub fn on_keepalive_ack(&mut self) {
        self.missed_keepalives = 0;
    }

    pub fn on_keepalive_missed(&mut self) -> bool {
        self.missed_keepalives = self.missed_keepalives.saturating_add(1);
        if self.missed_keepalives >= KEEPALIVE_MISS_THRESHOLD {
            self.state = CoolerState::Disconnected;
            true // Declared dead, trigger reconnect
        } else {
            false
        }
    }
}

/// Control mode for the external LCT liquid cooler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoolerMode {
    #[default]
    Auto,
    Manual,
}

/// High-level LCT cooler command queued for throttled BLE transmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoolerCommand {
    FanSpeed(u8),
    PumpVoltage(PumpVoltage),
    Rgb {
        red: u8,
        green: u8,
        blue: u8,
        state: RgbState,
    },
    TurnOffFan,
    TurnOffPump,
    TurnOffLed,
    Reset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandSlot {
    Fan,
    Pump,
    Rgb,
    Reset,
}

impl CoolerCommand {
    pub fn validate(self) -> Result<(), CoolerError> {
        match self {
            Self::FanSpeed(percent) if percent > 100 => Err(CoolerError::InvalidFanSpeed(percent)),
            Self::PumpVoltage(PumpVoltage::V12) => Err(CoolerError::V12Forbidden),
            _ => Ok(()),
        }
    }

    pub fn encode(self) -> Result<[u8; 8], CoolerError> {
        match self {
            Self::FanSpeed(percent) => CoolerPacketEncoder::fan_speed(percent),
            Self::PumpVoltage(voltage) => CoolerPacketEncoder::pump_voltage(voltage),
            Self::Rgb {
                red,
                green,
                blue,
                state,
            } => Ok(CoolerPacketEncoder::rgb(red, green, blue, state)),
            Self::TurnOffFan => Ok(CoolerPacketEncoder::turn_off(CMD_FAN)),
            Self::TurnOffPump => Ok(CoolerPacketEncoder::turn_off(CMD_PUMP)),
            Self::TurnOffLed => Ok(CoolerPacketEncoder::turn_off(CMD_RGB)),
            Self::Reset => Ok(CoolerPacketEncoder::reset()),
        }
    }

    fn slot(self) -> CommandSlot {
        match self {
            Self::FanSpeed(_) | Self::TurnOffFan => CommandSlot::Fan,
            Self::PumpVoltage(_) | Self::TurnOffPump => CommandSlot::Pump,
            Self::Rgb { .. } | Self::TurnOffLed => CommandSlot::Rgb,
            Self::Reset => CommandSlot::Reset,
        }
    }
}

/// Queued command stamped with a connection generation to cancel stale pre-disconnect writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuedCoolerCommand {
    pub generation: u64,
    pub command: CoolerCommand,
}

/// Coalescing, generation-aware, 80ms rate-limited command queue (`M5.6`).
#[derive(Clone)]
pub struct CoolerCommandQueue {
    generation: u64,
    queue: VecDeque<QueuedCoolerCommand>,
    limiter: BleWriteLimiter,
    last_peeked: Option<QueuedCoolerCommand>,
}

impl Default for CoolerCommandQueue {
    fn default() -> Self {
        Self::new(BLE_WRITE_GAP)
    }
}

impl CoolerCommandQueue {
    pub fn new(min_gap: Duration) -> Self {
        Self {
            generation: 0,
            queue: VecDeque::new(),
            limiter: BleWriteLimiter::new(min_gap),
            last_peeked: None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn pending_len(&self) -> usize {
        self.queue.len()
    }

    /// Removes any queued fan/pump commands while preserving pending RGB/Reset and the 80ms rate-limiter (`W1-11`).
    pub fn clear_fan_and_pump(&mut self) {
        self.queue
            .retain(|entry| !matches!(entry.command.slot(), CommandSlot::Fan | CommandSlot::Pump));
    }

    /// Cancels all pending commands and invalidates any previously stamped generation.
    pub fn bump_generation(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.queue.clear();
        self.generation
    }

    /// Validates and enqueues a command, coalescing superseded pending writes for the same subsystem.
    pub fn enqueue(&mut self, command: CoolerCommand) -> Result<(), CoolerError> {
        command.validate()?;
        let slot = command.slot();
        if let Some(existing) = self
            .queue
            .iter_mut()
            .find(|entry| entry.command.slot() == slot)
        {
            existing.command = command;
            existing.generation = self.generation;
        } else {
            self.queue.push_back(QueuedCoolerCommand {
                generation: self.generation,
                command,
            });
        }
        Ok(())
    }

    pub fn next_delay_at(&self, now: Instant) -> Duration {
        self.limiter.required_delay_at(now)
    }

    /// Peeks at the next ready command without removing it from the queue (`W1-05`).
    pub fn peek_ready_at(&mut self, now: Instant) -> Option<QueuedCoolerCommand> {
        while let Some(front) = self.queue.front() {
            if front.generation != self.generation {
                self.queue.pop_front();
                continue;
            }
            if !self.limiter.required_delay_at(now).is_zero() {
                return None;
            }
            let ready = *front;
            self.last_peeked = Some(ready);
            return Some(ready);
        }
        self.last_peeked = None;
        None
    }

    /// Removes the head command only if it still matches `expected` (same generation and command)
    /// and records the throttle timestamp. Returns `true` if the head was popped.
    pub fn commit_sent_command_at(&mut self, expected: QueuedCoolerCommand, now: Instant) -> bool {
        self.limiter.record_write_at(now);
        if self.queue.front() == Some(&expected) {
            self.queue.pop_front();
            if self.last_peeked == Some(expected) {
                self.last_peeked = None;
            }
            true
        } else {
            false
        }
    }

    /// Removes the head command after a confirmed transport write and records the throttle timestamp.
    ///
    /// When preceded by [`Self::peek_ready_at`], only pops the head if it still matches the peeked
    /// generation and command (preventing silent drops after coalescing or generation bumps).
    pub fn commit_sent_at(&mut self, now: Instant) {
        self.limiter.record_write_at(now);
        match self.last_peeked.take() {
            Some(expected) => {
                if self.queue.front() == Some(&expected) {
                    self.queue.pop_front();
                }
            }
            None => {
                if self
                    .queue
                    .front()
                    .is_some_and(|front| front.generation == self.generation)
                {
                    self.queue.pop_front();
                }
            }
        }
    }

    /// Leaves the failed command queued for retry on the same connection while advancing the 80ms
    /// BLE write-gap timer (`W1-05`).
    pub fn record_write_attempt_at(&mut self, now: Instant) {
        self.limiter.record_write_at(now);
    }

    /// Pops the next queued command if its generation is current and the 80ms BLE write gap elapsed.
    pub fn pop_ready_at(&mut self, now: Instant) -> Option<QueuedCoolerCommand> {
        let ready = self.peek_ready_at(now)?;
        self.commit_sent_command_at(ready, now);
        Some(ready)
    }
}

/// Persisted fan target distinguishing unset from explicit `Off` (`W1-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FanTarget {
    #[default]
    Unset,
    Off,
    Speed(u8),
}

/// Persisted pump voltage target (`PumpVoltage::Off` is explicit off).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PumpTarget {
    #[default]
    Unset,
    Voltage(PumpVoltage),
}

/// Persisted RGB target distinguishing unset from explicit `Off` (`W1-04`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RgbTarget {
    #[default]
    Unset,
    Off,
    Color {
        red: u8,
        green: u8,
        blue: u8,
        state: RgbState,
    },
}

#[allow(deprecated)] // Defense-in-depth clamp for legacy PumpVoltage::V12 until uccd removes its match arm.
fn from_core_pump_voltage(v: ucc_core::PumpVoltage) -> PumpVoltage {
    match v {
        ucc_core::PumpVoltage::V11 | ucc_core::PumpVoltage::V12 => PumpVoltage::V11,
        ucc_core::PumpVoltage::V7 => PumpVoltage::V7,
        ucc_core::PumpVoltage::V8 => PumpVoltage::V8,
        ucc_core::PumpVoltage::Off => PumpVoltage::Off,
    }
}

fn pump_voltage_rank(v: PumpVoltage) -> u8 {
    match v {
        PumpVoltage::Off => 0,
        PumpVoltage::V7 => 1,
        PumpVoltage::V8 => 2,
        PumpVoltage::V11 => 3,
        PumpVoltage::V12 => 4,
    }
}

/// Configuration for [`PumpStabilizer`], preventing rapid DC-voltage chatter on step boundaries.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PumpStabilizerConfig {
    /// EWMA smoothing factor (`0.0..=1.0`) when temperature is rising.
    pub alpha_up: f64,
    /// EWMA smoothing factor (`0.0..=1.0`) when temperature is falling.
    pub alpha_down: f64,
    /// Sustained time above a higher tier threshold before stepping pump voltage UP.
    pub step_up_dwell: Duration,
    /// Temperature hysteresis (°C) below threshold required before stepping DOWN between running tiers.
    pub step_down_hysteresis_c: i32,
    /// Sustained time below `(threshold - step_down_hysteresis_c)` before stepping DOWN between running tiers.
    pub step_down_dwell: Duration,
    /// Wider temperature hysteresis (°C) below threshold required before stopping (`Running -> Off`).
    pub stop_hysteresis_c: i32,
    /// Longer sustained time below `(threshold - stop_hysteresis_c)` before stopping (`Running -> Off`).
    pub stop_dwell: Duration,
    /// Raw temperature (°C) at or above which upward pump transitions bypass EWMA lag and dwell.
    pub emergency_step_up_temp_c: i32,
}

impl Default for PumpStabilizerConfig {
    fn default() -> Self {
        Self {
            alpha_up: PUMP_TEMP_ALPHA_UP,
            alpha_down: PUMP_TEMP_ALPHA_DOWN,
            step_up_dwell: PUMP_STEP_UP_DWELL,
            step_down_hysteresis_c: PUMP_STEP_DOWN_HYSTERESIS_C,
            step_down_dwell: PUMP_STEP_DOWN_DWELL,
            stop_hysteresis_c: PUMP_STOP_HYSTERESIS_C,
            stop_dwell: PUMP_STOP_DWELL,
            emergency_step_up_temp_c: PUMP_EMERGENCY_STEP_UP_TEMP_C,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PumpTransitionDir {
    Up,
    Down,
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingPumpTransition {
    dir: PumpTransitionDir,
    since: Instant,
}

/// 4-layer asymmetric stabilizer for discrete DC-voltage liquid-cooler pumps (`Off / 7V / 8V / 11V`).
///
/// Combines:
/// 1. Asymmetric EWMA temperature filtering (ignores 1 s CPU die boost spikes),
/// 2. Short step-up dwell (`3 s` default) with immediate high-temp bypass (`>= 85 °C`),
/// 3. Step-down hysteresis (`5 °C`) + dwell (`15 s`) between running tiers,
/// 4. Wider stop hysteresis (`6 °C`) + stop dwell (`45 s`) for `Running -> Off`.
#[derive(Debug, Clone)]
pub struct PumpStabilizer {
    config: PumpStabilizerConfig,
    filtered_temp: Option<f64>,
    current: Option<PumpVoltage>,
    pending: Option<PendingPumpTransition>,
}

impl Default for PumpStabilizer {
    fn default() -> Self {
        Self::new(PumpStabilizerConfig::default())
    }
}

impl PumpStabilizer {
    pub fn new(config: PumpStabilizerConfig) -> Self {
        Self {
            config,
            filtered_temp: None,
            current: None,
            pending: None,
        }
    }

    pub fn config(&self) -> PumpStabilizerConfig {
        self.config
    }

    pub fn filtered_temp(&self) -> Option<f64> {
        self.filtered_temp
    }

    pub fn current_voltage(&self) -> Option<PumpVoltage> {
        self.current
    }

    /// Resets filter and pending timers (e.g. on disconnect or suspend).
    pub fn reset(&mut self) {
        self.filtered_temp = None;
        self.current = None;
        self.pending = None;
    }

    /// Syncs the baseline voltage after an explicit Auto pump override and clears pending timers.
    pub fn sync_current(&mut self, voltage: PumpVoltage) {
        let clamped = match voltage {
            PumpVoltage::V12 => PumpVoltage::V11,
            other => other,
        };
        self.current = Some(clamped);
        self.pending = None;
    }

    fn lowest_running_tier_below(
        table: &[ucc_core::PumpPoint],
        current: PumpVoltage,
    ) -> Option<PumpVoltage> {
        let cur_rank = pump_voltage_rank(current);
        let mut lowest: Option<PumpVoltage> = None;
        for pt in table {
            if let Ok(core_v) = ucc_core::pump_speed_to_voltage(pt.speed.min(3)) {
                let hw_v = from_core_pump_voltage(core_v);
                let rank = pump_voltage_rank(hw_v);
                if rank > 0
                    && rank < cur_rank
                    && lowest.is_none_or(|best| rank < pump_voltage_rank(best))
                {
                    lowest = Some(hw_v);
                }
            }
        }
        lowest
    }

    /// Evaluates the next stabilized pump voltage for `temp_c` at timestamp `now`.
    ///
    /// When `force` is `true` or on the very first reading, initializes the filter and applies
    /// the curve target immediately without waiting for dwell timers.
    pub fn evaluate(
        &mut self,
        profile: &ucc_core::FanProfile,
        temp_c: i32,
        force: bool,
        now: Instant,
    ) -> PumpVoltage {
        let raw_target = from_core_pump_voltage(profile.get_pump_speed_for_temp(temp_c));

        if force || self.current.is_none() {
            self.filtered_temp = Some(temp_c as f64);
            self.current = Some(raw_target);
            self.pending = None;
            return raw_target;
        }
        let Some(current) = self.current else {
            return raw_target;
        };

        // Layer 1: Asymmetric EWMA temperature filter.
        let raw_f = temp_c as f64;
        let filtered = match self.filtered_temp {
            None => raw_f,
            Some(prev) => {
                let (raw_alpha, fallback) = if raw_f >= prev {
                    (self.config.alpha_up, PUMP_TEMP_ALPHA_UP)
                } else {
                    (self.config.alpha_down, PUMP_TEMP_ALPHA_DOWN)
                };
                const MIN_ALPHA: f64 = 1e-4;
                let alpha = if raw_alpha.is_finite() {
                    raw_alpha
                } else {
                    fallback
                }
                .clamp(MIN_ALPHA, 1.0);
                prev + alpha * (raw_f - prev)
            }
        };
        self.filtered_temp = Some(filtered);

        let cur_rank = pump_voltage_rank(current);
        let raw_rank = pump_voltage_rank(raw_target);

        // Layer 5: Emergency high-temp bypass for immediate ramp-up (and canceling any pending
        // step-down when already at or above the emergency target tier).
        if temp_c >= self.config.emergency_step_up_temp_c && raw_rank >= cur_rank {
            self.filtered_temp = Some(filtered.max(raw_f));
            self.current = Some(raw_target);
            self.pending = None;
            return raw_target;
        }

        // Use round (not floor) so sustained exact-threshold temperatures (e.g. 35/50/65 °C)
        // cannot stall indefinitely at the IEEE-754 f64 EWMA fixed point `T - ulp`.
        // Boundary 49 <-> 50 °C chatter is still rejected by `raw_rank > cur_rank` + `step_up_dwell`.
        let eval_temp = filtered.round() as i32;
        let up_target = from_core_pump_voltage(profile.get_pump_speed_for_temp(eval_temp));
        let up_rank = pump_voltage_rank(up_target);

        // Layer 2: Step-up with short spike-rejection dwell.
        // Require raw temperature to still be above the current tier so a step-up never fires
        // after a brief CPU boost spike has already ended while EWMA is still decaying.
        if up_rank > cur_rank && raw_rank > cur_rank {
            let since = match self.pending {
                Some(p) if p.dir == PumpTransitionDir::Up => p.since,
                _ => now,
            };
            self.pending = Some(PendingPumpTransition {
                dir: PumpTransitionDir::Up,
                since,
            });
            if now.saturating_duration_since(since) >= self.config.step_up_dwell {
                self.current = Some(up_target);
                self.pending = None;
                return up_target;
            }
            return current;
        }

        // Inside current tier (or waiting for EWMA to decay after a spike ended): no transition.
        if up_rank >= cur_rank {
            self.pending = None;
            return current;
        }

        // Never step down or stop while raw temperature is already back in or above the current tier.
        if raw_rank >= cur_rank {
            self.pending = None;
            return current;
        }

        // Layers 3 & 4: Step-down / stop with hysteresis + separate dwell.
        let down_check_temp = eval_temp.saturating_add(self.config.step_down_hysteresis_c);
        let down_target = from_core_pump_voltage(profile.get_pump_speed_for_temp(down_check_temp));
        let down_rank = pump_voltage_rank(down_target);

        if down_rank >= cur_rank {
            // Still inside step-down hysteresis deadband.
            self.pending = None;
            return current;
        }

        // Determine whether this is a running-tier step-down or a full stop (`Running -> Off`).
        let (dir, effective_target, required_dwell) = if down_target == PumpVoltage::Off {
            // If a lower running tier exists (e.g. 11V/8V -> 7V), step down to that quiet running
            // tier on `step_down_dwell` first instead of holding a loud high voltage for `stop_dwell`.
            if let Some(lower_running) =
                Self::lowest_running_tier_below(&profile.table_pump, current)
            {
                (
                    PumpTransitionDir::Down,
                    lower_running,
                    self.config.step_down_dwell,
                )
            } else {
                // Already at lowest running tier: enforce wider stop hysteresis before `Running -> Off`.
                let stop_check_temp = eval_temp.saturating_add(self.config.stop_hysteresis_c);
                let stop_target =
                    from_core_pump_voltage(profile.get_pump_speed_for_temp(stop_check_temp));
                if stop_target != PumpVoltage::Off {
                    self.pending = None;
                    return current;
                }
                (
                    PumpTransitionDir::Stop,
                    PumpVoltage::Off,
                    self.config.stop_dwell,
                )
            }
        } else {
            (
                PumpTransitionDir::Down,
                down_target,
                self.config.step_down_dwell,
            )
        };

        let since = match self.pending {
            Some(p) if p.dir == dir => p.since,
            _ => now,
        };
        self.pending = Some(PendingPumpTransition { dir, since });

        if now.saturating_duration_since(since) >= required_dwell {
            self.current = Some(effective_target);
            self.pending = None;
            return effective_target;
        }

        current
    }
}

/// Abstract BLE NUS TX transport for LCT21001/LCT22002 water coolers.
pub trait BleTransport: Send + Sync {
    fn is_connected(&self) -> bool;
    fn write_packet(&self, packet: [u8; 8]) -> Result<(), CoolerError>;
}

/// In-memory mock [`BleTransport`] recording all 8-byte packets written.
#[derive(Debug, Default)]
pub struct MockBleTransport {
    connected: std::sync::atomic::AtomicBool,
    packets: Arc<Mutex<Vec<[u8; 8]>>>,
}

impl MockBleTransport {
    pub fn new(connected: bool) -> Self {
        Self {
            connected: std::sync::atomic::AtomicBool::new(connected),
            packets: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn set_connected(&self, connected: bool) {
        self.connected
            .store(connected, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn packets(&self) -> Vec<[u8; 8]> {
        self.packets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear(&self) {
        self.packets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

impl BleTransport for MockBleTransport {
    fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn write_packet(&self, packet: [u8; 8]) -> Result<(), CoolerError> {
        if !self.is_connected() {
            return Err(CoolerError::NotConnected);
        }
        CoolerPacketEncoder::validate_tx_packet(&packet)?;
        self.packets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(packet);
        Ok(())
    }
}

/// High-level LCT cooler controller combining connection state, coalescing queue,
/// manual/auto mode, retry-safe queue flush, suspend cancellation, and reconnect restore (`M5.4`–`M5.7`).
pub struct CoolerController {
    state_machine: CoolerStateMachine,
    queue: CoolerCommandQueue,
    mode: CoolerMode,
    auto_fan: FanTarget,
    auto_pump: PumpTarget,
    manual_fan: FanTarget,
    manual_pump: PumpTarget,
    desired_rgb: RgbTarget,
    suspending: bool,
    overheat_override: bool,
    pump_stabilizer: PumpStabilizer,
}

impl Default for CoolerController {
    fn default() -> Self {
        Self::new()
    }
}

impl CoolerController {
    pub fn new() -> Self {
        Self {
            state_machine: CoolerStateMachine::new(),
            queue: CoolerCommandQueue::default(),
            mode: CoolerMode::Auto,
            auto_fan: FanTarget::Unset,
            auto_pump: PumpTarget::Unset,
            manual_fan: FanTarget::Unset,
            manual_pump: PumpTarget::Unset,
            desired_rgb: RgbTarget::Unset,
            suspending: false,
            overheat_override: false,
            pump_stabilizer: PumpStabilizer::default(),
        }
    }

    pub fn mode(&self) -> CoolerMode {
        self.mode
    }

    /// Switches between [`CoolerMode::Auto`] and [`CoolerMode::Manual`], purging stale queued
    /// fan/pump commands from the previous mode before enqueuing active targets (`W1-11`).
    pub fn set_mode(&mut self, mode: CoolerMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.queue.clear_fan_and_pump();
        self.enqueue_active_fan_and_pump();
    }

    pub fn state(&self) -> CoolerState {
        self.state_machine.state()
    }

    pub fn pending_len(&self) -> usize {
        self.queue.pending_len()
    }

    pub fn generation(&self) -> u64 {
        self.queue.generation()
    }

    pub fn is_overheat_override_active(&self) -> bool {
        self.overheat_override
    }

    pub fn desired_fan_target(&self) -> FanTarget {
        if self.overheat_override {
            return FanTarget::Speed(100);
        }
        match self.mode {
            CoolerMode::Auto => self.auto_fan,
            CoolerMode::Manual => self.manual_fan,
        }
    }

    pub fn desired_pump_target(&self) -> PumpTarget {
        if self.overheat_override {
            return PumpTarget::Voltage(PumpVoltage::V11);
        }
        match self.mode {
            CoolerMode::Auto => self.auto_pump,
            CoolerMode::Manual => self.manual_pump,
        }
    }

    pub fn desired_rgb_target(&self) -> RgbTarget {
        self.desired_rgb
    }

    /// Evaluates water cooler fan & pump curves for `temp_c` (`W1-11`).
    ///
    /// Always keeps the Auto targets up to date; only enqueues hardware commands when
    /// `mode() == CoolerMode::Auto` (never clobbering `Manual` overrides).
    pub fn apply_profile_temperature(
        &mut self,
        profile: &ucc_core::FanProfile,
        temp_c: i32,
    ) -> Result<(), CoolerError> {
        self.apply_profile_temperature_force(profile, temp_c, false)
    }

    /// Evaluates water cooler fan & pump curves for `temp_c`, optionally forcing hardware enqueue even
    /// when targets match cached `auto_fan`/`auto_pump` (used after connect or profile switch) (`M5.9`).
    pub fn apply_profile_temperature_force(
        &mut self,
        profile: &ucc_core::FanProfile,
        temp_c: i32,
        force: bool,
    ) -> Result<(), CoolerError> {
        self.apply_profile_temperature_at(
            profile,
            temp_c,
            force,
            crate::traits::RealClock::monotonic_now(),
        )
    }

    /// Evaluates water cooler fan & pump curves for `temp_c` at an explicit monotonic timestamp `now`.
    ///
    /// Uses [`PumpStabilizer`] to prevent rapid DC-voltage chatter across step boundaries while
    /// preserving immediate application on initial tick, `force == true`, or `>= 85 °C` emergency ramp-up.
    pub fn apply_profile_temperature_at(
        &mut self,
        profile: &ucc_core::FanProfile,
        temp_c: i32,
        force: bool,
        now: Instant,
    ) -> Result<(), CoolerError> {
        let sensor_invalid = !(1..=150).contains(&temp_c);
        let was_overheat = self.overheat_override;
        if sensor_invalid || temp_c >= OVERHEAT_TRIGGER_TEMP_C {
            self.overheat_override = true;
        } else if self.overheat_override && temp_c < OVERHEAT_RELEASE_TEMP_C {
            self.overheat_override = false;
        }
        let recovering_from_overheat = was_overheat && !self.overheat_override;

        let mut fan_changed = false;
        let mut pump_changed = false;

        if sensor_invalid {
            self.pump_stabilizer.reset();
        } else {
            let curve_fan = profile.get_water_cooler_fan_speed_for_temp(temp_c);
            let next_fan = if curve_fan >= 0 {
                FanTarget::Speed(curve_fan.clamp(0, 100) as u8)
            } else {
                FanTarget::Unset
            };

            let next_pump = if !profile.table_pump.is_empty() {
                PumpTarget::Voltage(self.pump_stabilizer.evaluate(
                    profile,
                    temp_c,
                    force || recovering_from_overheat,
                    now,
                ))
            } else {
                self.pump_stabilizer.reset();
                PumpTarget::Unset
            };

            fan_changed = next_fan != self.auto_fan;
            pump_changed = next_pump != self.auto_pump;
            self.auto_fan = next_fan;
            self.auto_pump = next_pump;
        }

        if self.overheat_override {
            if !was_overheat || force {
                self.queue.clear_fan_and_pump();
                self.queue.enqueue(CoolerCommand::FanSpeed(100))?;
                self.queue
                    .enqueue(CoolerCommand::PumpVoltage(PumpVoltage::V11))?;
            }
            return Ok(());
        }

        if was_overheat {
            self.queue.clear_fan_and_pump();
            self.enqueue_active_fan_and_pump();
            return Ok(());
        }

        if self.mode == CoolerMode::Auto {
            if force || fan_changed {
                Self::enqueue_fan_target(&mut self.queue, self.auto_fan)?;
            }
            if force || pump_changed {
                Self::enqueue_pump_target(&mut self.queue, self.auto_pump)?;
            }
        }
        Ok(())
    }

    /// Synchronizes manual fan/pump targets from the active profile (`M5.9`).
    ///
    /// Keeps `manual_fan`/`manual_pump` updated even while `Auto` mode is active, and
    /// enqueues only changed slot(s) when already in `Manual` mode without overheat override.
    pub fn apply_manual_profile_targets(
        &mut self,
        fan_speed: Option<u8>,
        pump_voltage_code: Option<i32>,
    ) {
        let mut fan_changed = false;
        let mut pump_changed = false;

        if let Some(spd) = fan_speed {
            let next_fan = if spd == 0 {
                FanTarget::Off
            } else {
                FanTarget::Speed(spd.min(100))
            };
            if next_fan != self.manual_fan {
                self.manual_fan = next_fan;
                fan_changed = true;
            }
        }
        if let Some(code) = pump_voltage_code {
            if let Ok(core_v) = ucc_core::PumpVoltage::from_discrete_code(code) {
                let hw_v = from_core_pump_voltage(core_v);
                if CoolerCommand::PumpVoltage(hw_v).validate().is_ok() {
                    let next_pump = PumpTarget::Voltage(hw_v);
                    if next_pump != self.manual_pump {
                        self.manual_pump = next_pump;
                        pump_changed = true;
                    }
                }
            }
        }
        if self.mode == CoolerMode::Manual && !self.overheat_override {
            if fan_changed {
                let _ = Self::enqueue_fan_target(&mut self.queue, self.manual_fan);
            }
            if pump_changed {
                let _ = Self::enqueue_pump_target(&mut self.queue, self.manual_pump);
            }
        }
    }

    /// Seeds `desired_rgb` from persisted config when no explicit RGB state has been set yet (`M5.9`).
    pub fn seed_desired_rgb_if_unset(&mut self, red: u8, green: u8, blue: u8, state: RgbState) {
        if self.desired_rgb == RgbTarget::Unset {
            self.desired_rgb = RgbTarget::Color {
                red,
                green,
                blue,
                state,
            };
        }
    }

    /// Re-enqueues current active fan, pump, and RGB targets (e.g. after debounced reconnect or profile switch) (`M5.9`).
    pub fn force_reapply_active_targets(&mut self) {
        self.queue.clear_fan_and_pump();
        self.enqueue_active_fan_and_pump();
        self.enqueue_desired_rgb();
    }

    pub fn set_fan_speed(&mut self, percent: u8) -> Result<(), CoolerError> {
        let cmd = CoolerCommand::FanSpeed(percent);
        cmd.validate()?;
        if self.overheat_override && percent < 100 {
            return Err(CoolerError::OverheatProtectionActive);
        }
        match self.mode {
            CoolerMode::Auto => self.auto_fan = FanTarget::Speed(percent),
            CoolerMode::Manual => self.manual_fan = FanTarget::Speed(percent),
        }
        self.queue.enqueue(cmd)
    }

    pub fn set_pump_voltage(&mut self, voltage: PumpVoltage) -> Result<(), CoolerError> {
        let cmd = CoolerCommand::PumpVoltage(voltage);
        cmd.validate()?;
        if self.overheat_override && voltage != PumpVoltage::V11 {
            return Err(CoolerError::OverheatProtectionActive);
        }
        match self.mode {
            CoolerMode::Auto => {
                self.auto_pump = PumpTarget::Voltage(voltage);
                self.pump_stabilizer.sync_current(voltage);
            }
            CoolerMode::Manual => self.manual_pump = PumpTarget::Voltage(voltage),
        }
        self.queue.enqueue(cmd)
    }

    /// Atomically validates `percent`, switches to [`CoolerMode::Manual`], and enqueues the command.
    ///
    /// Never switches away from [`CoolerMode::Auto`] if validation or queueing fails (`TA-02`).
    pub fn set_manual_fan_speed(&mut self, percent: u8) -> Result<(), CoolerError> {
        self.apply_manual_fan_cmd(CoolerCommand::FanSpeed(percent), FanTarget::Speed(percent))
    }

    /// Atomically validates `voltage`, switches to [`CoolerMode::Manual`], and enqueues the command (`TA-02`).
    pub fn set_manual_pump_voltage(&mut self, voltage: PumpVoltage) -> Result<(), CoolerError> {
        self.apply_manual_pump_cmd(
            CoolerCommand::PumpVoltage(voltage),
            PumpTarget::Voltage(voltage),
        )
    }

    /// Atomically switches to [`CoolerMode::Manual`] and turns off the cooler fan (`TA-02`).
    pub fn turn_off_manual_fan(&mut self) -> Result<(), CoolerError> {
        self.apply_manual_fan_cmd(CoolerCommand::TurnOffFan, FanTarget::Off)
    }

    /// Atomically switches to [`CoolerMode::Manual`] and turns off the cooler pump (`TA-02`).
    pub fn turn_off_manual_pump(&mut self) -> Result<(), CoolerError> {
        self.apply_manual_pump_cmd(
            CoolerCommand::TurnOffPump,
            PumpTarget::Voltage(PumpVoltage::Off),
        )
    }

    fn apply_manual_fan_cmd(
        &mut self,
        cmd: CoolerCommand,
        target: FanTarget,
    ) -> Result<(), CoolerError> {
        cmd.validate()?;
        if self.overheat_override && !matches!(cmd, CoolerCommand::FanSpeed(100)) {
            return Err(CoolerError::OverheatProtectionActive);
        }
        if self.mode != CoolerMode::Manual {
            let pump = self.desired_pump_target();
            let mut next_queue = self.queue.clone();
            next_queue.clear_fan_and_pump();
            Self::enqueue_pump_target(&mut next_queue, pump)?;
            next_queue.enqueue(cmd)?;
            self.queue = next_queue;
            self.mode = CoolerMode::Manual;
            if !self.overheat_override {
                self.manual_pump = pump;
            }
            self.manual_fan = target;
            return Ok(());
        }
        self.manual_fan = target;
        self.queue.enqueue(cmd)
    }

    fn apply_manual_pump_cmd(
        &mut self,
        cmd: CoolerCommand,
        target: PumpTarget,
    ) -> Result<(), CoolerError> {
        cmd.validate()?;
        if self.overheat_override && !matches!(cmd, CoolerCommand::PumpVoltage(PumpVoltage::V11)) {
            return Err(CoolerError::OverheatProtectionActive);
        }
        if self.mode != CoolerMode::Manual {
            let fan = self.desired_fan_target();
            let mut next_queue = self.queue.clone();
            next_queue.clear_fan_and_pump();
            Self::enqueue_fan_target(&mut next_queue, fan)?;
            next_queue.enqueue(cmd)?;
            self.queue = next_queue;
            self.mode = CoolerMode::Manual;
            if !self.overheat_override {
                self.manual_fan = fan;
            }
            self.manual_pump = target;
            return Ok(());
        }
        self.manual_pump = target;
        self.queue.enqueue(cmd)
    }

    pub fn set_rgb(
        &mut self,
        red: u8,
        green: u8,
        blue: u8,
        state: RgbState,
    ) -> Result<(), CoolerError> {
        self.desired_rgb = RgbTarget::Color {
            red,
            green,
            blue,
            state,
        };
        self.queue.enqueue(CoolerCommand::Rgb {
            red,
            green,
            blue,
            state,
        })
    }

    pub fn turn_off_fan(&mut self) -> Result<(), CoolerError> {
        if self.overheat_override {
            return Err(CoolerError::OverheatProtectionActive);
        }
        match self.mode {
            CoolerMode::Auto => self.auto_fan = FanTarget::Off,
            CoolerMode::Manual => self.manual_fan = FanTarget::Off,
        }
        self.queue.enqueue(CoolerCommand::TurnOffFan)
    }

    pub fn turn_off_pump(&mut self) -> Result<(), CoolerError> {
        if self.overheat_override {
            return Err(CoolerError::OverheatProtectionActive);
        }
        match self.mode {
            CoolerMode::Auto => {
                self.auto_pump = PumpTarget::Voltage(PumpVoltage::Off);
                self.pump_stabilizer.sync_current(PumpVoltage::Off);
            }
            CoolerMode::Manual => self.manual_pump = PumpTarget::Voltage(PumpVoltage::Off),
        }
        self.queue.enqueue(CoolerCommand::TurnOffPump)
    }

    pub fn turn_off_led(&mut self) -> Result<(), CoolerError> {
        self.desired_rgb = RgbTarget::Off;
        self.queue.enqueue(CoolerCommand::TurnOffLed)
    }

    /// Resets `desired_rgb` back to `RgbTarget::Unset` if it is currently `RgbTarget::Off` (`TA-05`).
    ///
    /// Used when restoring lid lighting after closing while the cooler LED state was `Unset`.
    pub fn clear_desired_rgb_if_off(&mut self) {
        if self.desired_rgb == RgbTarget::Off {
            self.desired_rgb = RgbTarget::Unset;
        }
    }

    /// Marks the cooler connected, clears stale queued items, and re-enqueues active
    /// fan/pump/RGB targets, including explicit `Off` states (`W1-04`, `M5.7`).
    pub fn on_connected(&mut self) {
        self.state_machine.on_connected();
        self.queue.bump_generation();
        self.enqueue_active_fan_and_pump();
        self.enqueue_desired_rgb();
    }

    pub fn on_disconnected(&mut self) {
        self.state_machine.on_disconnected();
        self.queue.bump_generation();
        self.pump_stabilizer.reset();
    }

    pub fn on_prepare_for_sleep(&mut self, suspending: bool) {
        self.suspending = suspending;
        if suspending {
            self.queue.bump_generation();
            self.state_machine.on_disconnected();
            self.pump_stabilizer.reset();
        }
    }

    /// Pops and transmits ready commands respecting the 80ms gap; leaves any failed packet
    /// at the head of the queue for retry on the same connection (`W1-05`).
    pub fn flush_ready(
        &mut self,
        transport: &dyn BleTransport,
        now: Instant,
    ) -> Result<usize, CoolerError> {
        if self.suspending || !self.state_machine.is_connected() || !transport.is_connected() {
            return Ok(0);
        }
        let mut sent = 0usize;
        while let Some(queued) = self.queue.peek_ready_at(now) {
            let pkt = queued.command.encode()?;
            match transport.write_packet(pkt) {
                Ok(()) => {
                    self.queue.commit_sent_command_at(queued, now);
                    sent += 1;
                }
                Err(err) => {
                    self.queue.record_write_attempt_at(now);
                    return Err(err);
                }
            }
        }
        Ok(sent)
    }

    /// Exposed for async BlueZ transport flushing without duplicating queue/state logic.
    #[cfg(feature = "bluez")]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn peek_ready_at(&mut self, now: Instant) -> Option<QueuedCoolerCommand> {
        if self.suspending || !self.state_machine.is_connected() {
            return None;
        }
        self.queue.peek_ready_at(now)
    }

    #[cfg(feature = "bluez")]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn commit_sent_command_at(
        &mut self,
        expected: QueuedCoolerCommand,
        now: Instant,
    ) -> bool {
        self.queue.commit_sent_command_at(expected, now)
    }

    #[cfg(feature = "bluez")]
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn record_write_attempt_at(&mut self, now: Instant) {
        self.queue.record_write_attempt_at(now);
    }

    pub fn next_flush_delay_at(&self, now: Instant) -> Duration {
        self.queue.next_delay_at(now)
    }

    fn enqueue_fan_target(
        queue: &mut CoolerCommandQueue,
        target: FanTarget,
    ) -> Result<(), CoolerError> {
        match target {
            FanTarget::Unset => Ok(()),
            FanTarget::Off => queue.enqueue(CoolerCommand::TurnOffFan),
            FanTarget::Speed(spd) => queue.enqueue(CoolerCommand::FanSpeed(spd)),
        }
    }

    fn enqueue_pump_target(
        queue: &mut CoolerCommandQueue,
        target: PumpTarget,
    ) -> Result<(), CoolerError> {
        match target {
            PumpTarget::Unset => Ok(()),
            PumpTarget::Voltage(PumpVoltage::Off) => queue.enqueue(CoolerCommand::TurnOffPump),
            PumpTarget::Voltage(v) => queue.enqueue(CoolerCommand::PumpVoltage(v)),
        }
    }

    fn enqueue_active_fan_and_pump(&mut self) {
        let fan = self.desired_fan_target();
        let pump = self.desired_pump_target();
        let _ = Self::enqueue_fan_target(&mut self.queue, fan);
        let _ = Self::enqueue_pump_target(&mut self.queue, pump);
    }

    fn enqueue_desired_rgb(&mut self) {
        let _ = match self.desired_rgb {
            RgbTarget::Unset => Ok(()),
            RgbTarget::Off => self.queue.enqueue(CoolerCommand::TurnOffLed),
            RgbTarget::Color {
                red,
                green,
                blue,
                state,
            } => self.queue.enqueue(CoolerCommand::Rgb {
                red,
                green,
                blue,
                state,
            }),
        };
    }
}

/// Shared 3-step LCT cooler selection used by both BlueZ and WinRT transports (`M5.5`):
/// 1. Strictly pin to a saved non-empty MAC address (never falling back on mismatch),
/// 2. Match a unique case-insensitive saved name when no MAC is saved, or
/// 3. Select the sole discovered device when no saved identity is configured.
pub(crate) fn select_cooler_by<'a, T>(
    devices: &'a [T],
    saved_address: Option<&str>,
    saved_name: Option<&str>,
    matches_address: impl Fn(&T, &str) -> bool,
    device_name: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    if devices.is_empty() {
        return None;
    }

    if let Some(target_addr) = saved_address.map(str::trim).filter(|s| !s.is_empty()) {
        return devices.iter().find(|d| matches_address(d, target_addr));
    }

    if let Some(target_name) = saved_name.map(str::trim).filter(|s| !s.is_empty()) {
        let mut matches = devices
            .iter()
            .filter(|d| device_name(d).trim().eq_ignore_ascii_case(target_name));
        return match (matches.next(), matches.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        };
    }

    if devices.len() == 1 {
        Some(&devices[0])
    } else {
        None
    }
}

#[cfg(test)]
mod review_regression_tests {
    use super::*;

    #[test]
    fn zero_temp_triggers_and_preserves_overheat_override() {
        let mut ctrl = CoolerController::new();
        let profile = ucc_core::FanProfile::default();
        ctrl.apply_profile_temperature(&profile, 96).unwrap();
        assert!(ctrl.overheat_override);
        // 0 C is an invalid sensor reading and must NOT release overheat override.
        ctrl.apply_profile_temperature(&profile, 0).unwrap();
        assert!(ctrl.overheat_override);

        let mut ctrl2 = CoolerController::new();
        ctrl2.apply_profile_temperature(&profile, 0).unwrap();
        assert!(ctrl2.overheat_override);
    }

    fn sample_three_tier_profile() -> ucc_core::FanProfile {
        ucc_core::FanProfile {
            table_pump: vec![
                ucc_core::PumpPoint::new(35, 1), // 7V
                ucc_core::PumpPoint::new(50, 2), // 8V
                ucc_core::PumpPoint::new(65, 3), // 11V
            ],
            ..Default::default()
        }
    }

    #[test]
    fn pump_stabilizer_prevents_boundary_chatter_at_49_50c() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        // First reading initializes immediately to 7V.
        ctrl.apply_profile_temperature_at(&profile, 49, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );

        // Oscillate 49 <-> 50 C every second for 30 seconds: must stay steady at 7V.
        for sec in 1..=30 {
            let temp = if sec % 2 == 1 { 50 } else { 49 };
            ctrl.apply_profile_temperature_at(&profile, temp, false, t0 + Duration::from_secs(sec))
                .unwrap();
            assert_eq!(
                ctrl.desired_pump_target(),
                PumpTarget::Voltage(PumpVoltage::V7),
                "unexpected chatter at sec={sec} temp={temp}"
            );
        }
    }

    #[test]
    fn pump_stabilizer_rejects_short_spike_and_steps_up_after_3s_dwell() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        ctrl.apply_profile_temperature_at(&profile, 48, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );

        // 2-second CPU boost spike to 56 C, then back to 48 C -> stays 7V.
        ctrl.apply_profile_temperature_at(&profile, 56, false, t0 + Duration::from_secs(1))
            .unwrap();
        ctrl.apply_profile_temperature_at(&profile, 56, false, t0 + Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );
        ctrl.apply_profile_temperature_at(&profile, 48, false, t0 + Duration::from_secs(3))
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );

        // Sustained load at 58 C -> EWMA crosses 50 C and after 3s dwell steps to 8V.
        let mut stepped_at = None;
        for sec in 4..=12 {
            ctrl.apply_profile_temperature_at(&profile, 58, false, t0 + Duration::from_secs(sec))
                .unwrap();
            if ctrl.desired_pump_target() == PumpTarget::Voltage(PumpVoltage::V8) {
                stepped_at = Some(sec);
                break;
            }
        }
        assert!(
            stepped_at.is_some_and(|s| s >= 7),
            "expected step-up after >=3s sustained dwell, got {stepped_at:?}"
        );
    }

    #[test]
    fn pump_stabilizer_enforces_5c_hysteresis_and_15s_dwell_on_step_down() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        // Start at 8V (55 C).
        ctrl.apply_profile_temperature_at(&profile, 55, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V8)
        );

        // Drop to 46 C (within 5 C hysteresis of 50 C threshold): must stay 8V even after 60s.
        for sec in 1..=60 {
            ctrl.apply_profile_temperature_at(&profile, 46, false, t0 + Duration::from_secs(sec))
                .unwrap();
            assert_eq!(
                ctrl.desired_pump_target(),
                PumpTarget::Voltage(PumpVoltage::V8)
            );
        }

        // Now drop well below 45 C (35 C): must wait for EWMA < 45 C + 15s dwell before 8V -> 7V.
        let mut dropped_at = None;
        for sec in 61..=100 {
            ctrl.apply_profile_temperature_at(&profile, 35, false, t0 + Duration::from_secs(sec))
                .unwrap();
            if ctrl.desired_pump_target() == PumpTarget::Voltage(PumpVoltage::V7) {
                dropped_at = Some(sec);
                break;
            }
        }
        let sec = dropped_at.expect("pump should step down to 7V after hysteresis + 15s dwell");
        assert!(
            sec >= 76,
            "step-down occurred too early at sec={sec} (expected >= 76)"
        );
    }

    #[test]
    fn pump_stabilizer_enforces_6c_hysteresis_and_45s_stop_dwell_for_off() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        // Start at 7V (36 C).
        ctrl.apply_profile_temperature_at(&profile, 36, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );

        // Cool to 30 C (within 6 C stop deadband of 35 C threshold): must stay 7V for 90s.
        for sec in 1..=90 {
            ctrl.apply_profile_temperature_at(&profile, 30, false, t0 + Duration::from_secs(sec))
                .unwrap();
            assert_eq!(
                ctrl.desired_pump_target(),
                PumpTarget::Voltage(PumpVoltage::V7)
            );
        }

        // Cool to 22 C (well below 29 C): must hold 7V for >= 45s before stopping to Off.
        let mut stopped_at = None;
        for sec in 91..=160 {
            ctrl.apply_profile_temperature_at(&profile, 22, false, t0 + Duration::from_secs(sec))
                .unwrap();
            if ctrl.desired_pump_target() == PumpTarget::Voltage(PumpVoltage::Off) {
                stopped_at = Some(sec);
                break;
            }
        }
        let sec = stopped_at.expect("pump should stop to Off after 6 C hysteresis + 45s dwell");
        assert!(
            sec >= 136,
            "pump stopped too early at sec={sec} (expected >= 136)"
        );
    }

    #[test]
    fn pump_stabilizer_multi_tier_drop_uses_quiet_7v_before_off() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        // Start at 11V (70 C).
        ctrl.apply_profile_temperature_at(&profile, 70, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );

        // Sudden drop to 20 C: should step down to quiet 7V first (not wait 45s at loud 11V),
        // then later stop to Off after 45s at 7V.
        let mut saw_v7_at = None;
        let mut saw_off_at = None;
        for sec in 1..=120 {
            ctrl.apply_profile_temperature_at(&profile, 20, false, t0 + Duration::from_secs(sec))
                .unwrap();
            match ctrl.desired_pump_target() {
                PumpTarget::Voltage(PumpVoltage::V7) if saw_v7_at.is_none() => {
                    saw_v7_at = Some(sec);
                }
                PumpTarget::Voltage(PumpVoltage::Off) if saw_off_at.is_none() => {
                    saw_off_at = Some(sec);
                    break;
                }
                _ => {}
            }
        }
        let v7_sec = saw_v7_at.expect("must pass through quiet 7V tier");
        let off_sec = saw_off_at.expect("must eventually stop to Off");
        assert!(
            off_sec >= v7_sec + 45,
            "expected >= 45s stop dwell at 7V before Off (v7={v7_sec}, off={off_sec})"
        );
    }

    #[test]
    fn pump_stabilizer_emergency_bypass_and_force_apply_immediately() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        ctrl.apply_profile_temperature_at(&profile, 40, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );

        // Emergency 85 C bypasses EWMA and 3s dwell immediately -> 11V.
        ctrl.apply_profile_temperature_at(&profile, 85, false, t0 + Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );

        // Explicit force=true (e.g. profile switch) applies immediately without waiting for dwell.
        ctrl.apply_profile_temperature_at(&profile, 40, true, t0 + Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );
    }
    #[test]
    fn validate_tx_packet_enforces_v12_ban_and_voltage_code_on_byte_4() {
        // Raw V12 pump packet: byte 3 is duty (60), byte 4 is V12 (0x01) -> MUST be rejected.
        let v12_pkt = [
            PACKET_HEADER,
            CMD_PUMP,
            0x01,
            60,
            PumpVoltage::V12 as u8,
            0x00,
            0x00,
            PACKET_FOOTER,
        ];
        assert_eq!(
            CoolerPacketEncoder::validate_tx_packet(&v12_pkt),
            Err(CoolerError::V12Forbidden)
        );

        // MockBleTransport must enforce validate_tx_packet (rejecting V12).
        let transport = MockBleTransport::new(true);
        assert_eq!(
            transport.write_packet(v12_pkt),
            Err(CoolerError::V12Forbidden)
        );

        // Valid pump packet with duty 1% in byte 3 and safe V7 (0x02) in byte 4 -> allowed.
        let low_duty_v7_pkt = [
            PACKET_HEADER,
            CMD_PUMP,
            0x01,
            0x01,
            PumpVoltage::V7 as u8,
            0x00,
            0x00,
            PACKET_FOOTER,
        ];
        assert_eq!(
            CoolerPacketEncoder::validate_tx_packet(&low_duty_v7_pkt),
            Ok(())
        );

        // Unknown pump voltage code (0x09) in byte 4 when enabled -> InvalidVoltageCode.
        let bad_voltage_pkt = [
            PACKET_HEADER,
            CMD_PUMP,
            0x01,
            60,
            0x09,
            0x00,
            0x00,
            PACKET_FOOTER,
        ];
        assert_eq!(
            CoolerPacketEncoder::validate_tx_packet(&bad_voltage_pkt),
            Err(CoolerError::InvalidVoltageCode(0x09))
        );

        // Disabled pump packet (turn_off) -> allowed.
        assert_eq!(
            CoolerPacketEncoder::validate_tx_packet(&CoolerPacketEncoder::turn_off(CMD_PUMP)),
            Ok(())
        );
    }

    #[test]
    fn pump_stabilizer_steps_up_at_exact_50c_threshold_without_stalling() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        ctrl.apply_profile_temperature_at(&profile, 49, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V7)
        );

        // Sustained exact 50 C must cross 49.5 and step up to 8V after 3s dwell (no T - ulp stall).
        let mut stepped_at = None;
        for sec in 1..=10 {
            ctrl.apply_profile_temperature_at(&profile, 50, false, t0 + Duration::from_secs(sec))
                .unwrap();
            if ctrl.desired_pump_target() == PumpTarget::Voltage(PumpVoltage::V8) {
                stepped_at = Some(sec);
                break;
            }
        }
        assert!(
            stepped_at.is_some_and(|s| (4..=6).contains(&s)),
            "expected step-up at exact 50 C within 4..=6s, got {stepped_at:?}"
        );
    }

    #[test]
    fn pump_stabilizer_does_not_step_down_on_86c_spike_during_step_down_dwell() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        // Start at 11V (70 C), then cool at 20 C for 16s so a 15s step-down dwell is about to expire.
        ctrl.apply_profile_temperature_at(&profile, 70, false, t0)
            .unwrap();
        for sec in 1..=16 {
            ctrl.apply_profile_temperature_at(&profile, 20, false, t0 + Duration::from_secs(sec))
                .unwrap();
        }
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );

        // Sudden 86 C spike at sec=17 must hold 11V, snap filtered_temp, and cancel step-down dwell.
        ctrl.apply_profile_temperature_at(&profile, 86, false, t0 + Duration::from_secs(17))
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );

        // Likewise, a non-emergency spike back into the current tier (75 C) must not step down.
        let mut ctrl2 = CoolerController::new();
        ctrl2
            .apply_profile_temperature_at(&profile, 70, false, t0)
            .unwrap();
        for sec in 1..=16 {
            ctrl2
                .apply_profile_temperature_at(&profile, 20, false, t0 + Duration::from_secs(sec))
                .unwrap();
        }
        ctrl2
            .apply_profile_temperature_at(&profile, 75, false, t0 + Duration::from_secs(17))
            .unwrap();
        assert_eq!(
            ctrl2.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );
    }

    #[test]
    fn sensor_invalid_overheat_recovery_at_75c_immediately_applies_live_tier() {
        let mut ctrl = CoolerController::new();
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        // Start cool at 30 C (pump Off).
        ctrl.apply_profile_temperature_at(&profile, 30, false, t0)
            .unwrap();
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::Off)
        );

        // Invalid sensor reading triggers overheat failsafe (11V) and resets stale stabilizer state.
        ctrl.apply_profile_temperature_at(&profile, 0, false, t0 + Duration::from_secs(1))
            .unwrap();
        assert!(ctrl.is_overheat_override_active());
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );

        // Sensor recovers at 75 C (< 80 C release): must immediately stay at 11V, NOT drop to Off.
        ctrl.apply_profile_temperature_at(&profile, 75, false, t0 + Duration::from_secs(2))
            .unwrap();
        assert!(!ctrl.is_overheat_override_active());
        assert_eq!(
            ctrl.desired_pump_target(),
            PumpTarget::Voltage(PumpVoltage::V11)
        );
    }

    #[test]
    fn command_queue_commit_does_not_drop_coalesced_or_new_generation_head() {
        let mut queue = CoolerCommandQueue::default();
        let t0 = Instant::now();

        queue.enqueue(CoolerCommand::FanSpeed(50)).unwrap();
        let peeked = queue.peek_ready_at(t0).expect("head ready");
        assert_eq!(peeked.command, CoolerCommand::FanSpeed(50));

        // Coalesce a newer fan target while the peeked write is in flight.
        queue.enqueue(CoolerCommand::FanSpeed(80)).unwrap();
        // Checked commit for the old command must NOT pop the newer 80% command.
        assert!(!queue.commit_sent_command_at(peeked, t0));
        assert_eq!(queue.pending_len(), 1);
        assert_eq!(
            queue.peek_ready_at(t0 + BLE_WRITE_GAP).map(|q| q.command),
            Some(CoolerCommand::FanSpeed(80))
        );

        // Similarly, bump_generation + new enqueue between peek and commit_sent_at must not drop.
        let t1 = t0 + BLE_WRITE_GAP;
        let _peeked2 = queue.peek_ready_at(t1).expect("head ready");
        queue.bump_generation();
        queue.enqueue(CoolerCommand::FanSpeed(100)).unwrap();
        queue.commit_sent_at(t1);
        assert_eq!(queue.pending_len(), 1);
        assert_eq!(
            queue.peek_ready_at(t1 + BLE_WRITE_GAP).map(|q| q.command),
            Some(CoolerCommand::FanSpeed(100))
        );
    }

    #[test]
    #[allow(deprecated)]
    fn from_core_pump_voltage_and_sync_current_clamp_v12_to_v11() {
        assert_eq!(
            from_core_pump_voltage(ucc_core::PumpVoltage::V12),
            PumpVoltage::V11
        );
        assert_eq!(
            from_core_pump_voltage(ucc_core::PumpVoltage::V11),
            PumpVoltage::V11
        );
        assert_eq!(
            from_core_pump_voltage(ucc_core::PumpVoltage::V8),
            PumpVoltage::V8
        );
        assert_eq!(
            from_core_pump_voltage(ucc_core::PumpVoltage::V7),
            PumpVoltage::V7
        );
        assert_eq!(
            from_core_pump_voltage(ucc_core::PumpVoltage::Off),
            PumpVoltage::Off
        );

        let mut stab = PumpStabilizer::default();
        stab.sync_current(PumpVoltage::V12);
        assert_eq!(stab.current_voltage(), Some(PumpVoltage::V11));
    }

    #[test]
    fn pump_stabilizer_non_finite_alpha_falls_back_safely() {
        let profile = sample_three_tier_profile();
        let t0 = Instant::now();

        let mut stab = PumpStabilizer::new(PumpStabilizerConfig {
            alpha_up: f64::NAN,
            alpha_down: f64::INFINITY,
            ..Default::default()
        });
        assert_eq!(stab.evaluate(&profile, 40, false, t0), PumpVoltage::V7);
        assert_eq!(stab.filtered_temp(), Some(40.0));

        // Rising step with NaN alpha_up falls back to PUMP_TEMP_ALPHA_UP.
        let _ = stab.evaluate(&profile, 60, false, t0 + Duration::from_secs(1));
        let rising = stab.filtered_temp().unwrap();
        assert!(rising.is_finite());
        assert!((rising - (40.0 + PUMP_TEMP_ALPHA_UP * 20.0)).abs() < 1e-9);

        // Falling step with +inf alpha_down falls back to PUMP_TEMP_ALPHA_DOWN.
        let _ = stab.evaluate(&profile, 30, false, t0 + Duration::from_secs(2));
        let falling = stab.filtered_temp().unwrap();
        assert!(falling.is_finite());
        assert!((falling - (rising + PUMP_TEMP_ALPHA_DOWN * (30.0 - rising))).abs() < 1e-9);
    }

    #[test]
    fn state_machine_and_queue_counters_do_not_overflow() {
        let mut sm = CoolerStateMachine::new();
        sm.consecutive_failures = u32::MAX;
        assert!(sm.on_connection_failure());
        assert_eq!(sm.consecutive_failures, u32::MAX);

        sm.missed_keepalives = u32::MAX;
        assert!(sm.on_keepalive_missed());
        assert_eq!(sm.missed_keepalives, u32::MAX);

        let mut q = CoolerCommandQueue {
            generation: u64::MAX,
            ..Default::default()
        };
        assert_eq!(q.bump_generation(), 0);
        assert_eq!(q.generation(), 0);
    }
}
