// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room full 255-opcode banked MCS-51 + virtual ITE IT5571 SoC/board Tier 2 VM.
//!
//! Designed strictly for local/isolated `STAND.TIER2` execution (`ADR-18`, `F04`, `C08..C10`):
//! - Zero proprietary ROM bytes or disassembly stored inside the repository.
//! - Deterministic execution over integer machine cycles and `boot_ns` (`Mode A` compatible).
//! - Complete 255-opcode MCS-51 ISA (`0xA5` reserved opcode fails closed with `IllegalOpcode`).
//! - Keil L51 code banking via `P1[2:0]` (`0x8000..=0xFFFF`) + common bank (`0x0000..=0x7FFF`).
//! - Generic ITE IT5571 virtual peripherals: Chip ID (`0x2000..=0x200F`), SMFI/eFlash indirect read
//!   (`0x103B..=0x103F`), Timer 0/1/2 + interrupt dispatch (`IE`, `TCON`, `T2CON`, `RETI`),
//!   non-blocking SMBus/PMC/KBC/PWM/ADC/GPIO backing, and XRAM (`0x0400..=0x0FFF`) observation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Default machine cycle period (125 ns @ 8 MHz effective instruction clock).
pub const DEFAULT_NS_PER_CYCLE: u64 = 125;
/// Maximum supported ROM image size (256 KiB = common + 7 banks, or 128 KiB IT5571 eFlash).
pub const MAX_ROM_BYTES: usize = 256 * 1024;
/// XDATA address space size (64 KiB covering XRAM `0x0000..=0x0FFF` and MMIO `0x1000..=0xFFFF`).
pub const XDATA_SIZE: usize = 65_536;

// Canonical 8051 / 8052 SFR addresses (`0x80..=0xFF`, indexed as `addr - 0x80`).
pub const SFR_P0: u8 = 0x80;
pub const SFR_SP: u8 = 0x81;
pub const SFR_DPL: u8 = 0x82;
pub const SFR_DPH: u8 = 0x83;
pub const SFR_PCON: u8 = 0x87;
pub const SFR_TCON: u8 = 0x88;
pub const SFR_TMOD: u8 = 0x89;
pub const SFR_TL0: u8 = 0x8A;
pub const SFR_TL1: u8 = 0x8B;
pub const SFR_TH0: u8 = 0x8C;
pub const SFR_TH1: u8 = 0x8D;
pub const SFR_P1: u8 = 0x90;
pub const SFR_SCON: u8 = 0x98;
pub const SFR_SBUF: u8 = 0x99;
pub const SFR_P2: u8 = 0xA0;
pub const SFR_IE: u8 = 0xA8;
pub const SFR_P3: u8 = 0xB0;
pub const SFR_IP: u8 = 0xB8;
pub const SFR_T2CON: u8 = 0xC8;
pub const SFR_RCAP2L: u8 = 0xCA;
pub const SFR_RCAP2H: u8 = 0xCB;
pub const SFR_TL2: u8 = 0xCC;
pub const SFR_TH2: u8 = 0xCD;
pub const SFR_PSW: u8 = 0xD0;
pub const SFR_ACC: u8 = 0xE0;
pub const SFR_B: u8 = 0xF0;

const PSW_CY: u8 = 0x80;
const PSW_AC: u8 = 0x40;
const PSW_OV: u8 = 0x04;
const PSW_P: u8 = 0x01;

// Standard IT5571 MMIO registers modeled by the virtual SoC/board layer.
const MMIO_GCTRL_EFLASH_BASE: u16 = 0x1000;
const MMIO_ECINDAR0: u16 = 0x103B;
const MMIO_ECINDAR1: u16 = 0x103C;
const MMIO_ECINDAR2: u16 = 0x103D;
const MMIO_ECINDAR3: u16 = 0x103E;
const MMIO_ECINDDR: u16 = 0x103F;
const MMIO_CHIPID1: u16 = 0x2000;
const MMIO_CHIPID2: u16 = 0x2001;
const MMIO_CHIPVER: u16 = 0x2002;
const MMIO_RSTS: u16 = 0x2006;

/// Fail-closed execution error for the Tier 2 IT5571 VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tier2Error {
    /// ROM is empty or exceeds [`MAX_ROM_BYTES`].
    InvalidRomSize { size: usize, max_size: usize },
    /// Reserved 8051 opcode `0xA5` encountered (fail-closed).
    IllegalOpcode { bank: u8, pc: u16, opcode: u8 },
    /// Instruction fetch attempted beyond ROM bounds.
    FetchOutOfBounds {
        bank: u8,
        pc: u16,
        file_offset: usize,
        rom_len: usize,
    },
    /// Invalid hardware configuration parameter.
    InvalidConfig(String),
}

impl fmt::Display for Tier2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRomSize { size, max_size } => {
                write!(f, "ROM size {size} invalid (must be 1..={max_size} bytes)")
            }
            Self::IllegalOpcode { bank, pc, opcode } => {
                write!(
                    f,
                    "illegal/reserved 8051 opcode 0x{opcode:02X} at bank={bank} PC=0x{pc:04X}"
                )
            }
            Self::FetchOutOfBounds {
                bank,
                pc,
                file_offset,
                rom_len,
            } => write!(
                f,
                "ROM fetch out of bounds at bank={bank} PC=0x{pc:04X} (offset=0x{file_offset:05X}, rom_len={rom_len})"
            ),
            Self::InvalidConfig(msg) => write!(f, "invalid Tier 2 board config: {msg}"),
        }
    }
}

impl std::error::Error for Tier2Error {}

/// Outcome of a bounded Tier 2 VM step quantum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tier2StepOutcome {
    QuantumExhausted {
        executed_instructions: u64,
        executed_cycles: u64,
        boot_ns: u64,
    },
}

/// Virtual ITE IT5571 SoC/board configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct It5571BoardConfig {
    /// Chip ID byte 1 (`0x2000`, `0x55` for IT5571).
    pub chip_id_hi: u8,
    /// Chip ID byte 2 (`0x2001`, `0x71` for IT5571).
    pub chip_id_lo: u8,
    /// Chip revision (`0x2002`, `0x07` on N133MRO62 IT5571).
    pub chip_ver: u8,
    /// Initial reset status register (`0x2006`).
    pub reset_status: u8,
    /// Cycle period in nanoseconds.
    pub ns_per_cycle: u64,
    /// Optional initial XDATA/MMIO byte overrides (e.g. virtual board straps/sensors).
    pub initial_xdata: BTreeMap<u16, u8>,
}

impl Default for It5571BoardConfig {
    fn default() -> Self {
        Self::it5571_virtual()
    }
}

impl It5571BoardConfig {
    /// Generic virtual ITE IT5571 configuration (`CHIPID=0x5571`, rev `0x07`, 8 MHz clock).
    #[must_use]
    pub fn it5571_virtual() -> Self {
        let mut initial_xdata = BTreeMap::new();
        // Virtual ADC/PWM defaults and non-busy SMFI/PMC/SMBus flags.
        initial_xdata.insert(0x1001, 0x00);
        initial_xdata.insert(0x1500, 0x00); // PM1STS: not busy
        initial_xdata.insert(0x1504, 0x00); // PM2STS: not busy
        initial_xdata.insert(0x1300, 0x00); // KBC STS: not busy
        Self {
            chip_id_hi: 0x55,
            chip_id_lo: 0x71,
            chip_ver: 0x07,
            reset_status: 0x00,
            ns_per_cycle: DEFAULT_NS_PER_CYCLE,
            initial_xdata,
        }
    }
}

/// Clean-room full 255-opcode banked 8051 / ITE IT5571 virtual machine.
const XRAM_WINDOW_SIZE: usize = 0x0C00;
const MMIO_WINDOW_SIZE: usize = 0x1_0000 - MMIO_GCTRL_EFLASH_BASE as usize;

#[derive(Debug, Clone)]
pub struct Tier2It5571Vm {
    rom: Vec<u8>,
    config: It5571BoardConfig,
    iram: [u8; 256],
    sfr: [u8; 128],
    xdata: Box<[u8; XDATA_SIZE]>,
    pc: u16,
    boot_ns: u64,
    total_instructions: u64,
    total_cycles: u64,
    active_irq_prio: u8,
    irq_inhibit_next: bool,
    irq_count: u64,
    visited_banks: BTreeSet<u8>,
    visited_banks_mask: u8,
    xram_write_counts: Box<[u64; XRAM_WINDOW_SIZE]>,
    mmio_read_counts: Box<[u64; MMIO_WINDOW_SIZE]>,
    pc_sample_counts: Vec<u64>,
    smfi_spi_cmd: u8,
    smfi_spi_byte_idx: u8,
    smfi_spi_addr: u32,
}

impl Tier2It5571Vm {
    /// Constructs a new Tier 2 VM positioned at hardware reset (`PC = 0x0000`, bank 0).
    pub fn from_rom(rom: Vec<u8>, config: It5571BoardConfig) -> Result<Self, Tier2Error> {
        if rom.is_empty() || rom.len() > MAX_ROM_BYTES {
            return Err(Tier2Error::InvalidRomSize {
                size: rom.len(),
                max_size: MAX_ROM_BYTES,
            });
        }
        if config.ns_per_cycle == 0 {
            return Err(Tier2Error::InvalidConfig(
                "ns_per_cycle must be > 0".to_string(),
            ));
        }

        let rom_len = rom.len();
        let mut vm = Self {
            rom,
            config,
            iram: [0u8; 256],
            sfr: [0u8; 128],
            xdata: vec![0u8; XDATA_SIZE]
                .into_boxed_slice()
                .try_into()
                .map_err(|_| Tier2Error::InvalidConfig("XDATA_SIZE mismatch".to_string()))?,
            pc: 0x0000,
            boot_ns: 0,
            total_instructions: 0,
            total_cycles: 0,
            active_irq_prio: 0,
            irq_inhibit_next: false,
            irq_count: 0,
            visited_banks: BTreeSet::new(),
            visited_banks_mask: 0,
            xram_write_counts: vec![0u64; XRAM_WINDOW_SIZE]
                .into_boxed_slice()
                .try_into()
                .map_err(|_| Tier2Error::InvalidConfig("XRAM_WINDOW_SIZE mismatch".to_string()))?,
            mmio_read_counts: vec![0u64; MMIO_WINDOW_SIZE]
                .into_boxed_slice()
                .try_into()
                .map_err(|_| Tier2Error::InvalidConfig("MMIO_WINDOW_SIZE mismatch".to_string()))?,
            pc_sample_counts: vec![0u64; rom_len],
            smfi_spi_cmd: 0,
            smfi_spi_byte_idx: 0,
            smfi_spi_addr: 0,
        };
        vm.apply_reset_defaults();
        Ok(vm)
    }

    /// Applies non-zero 8051 reset SFR defaults, board MMIO identity, and initial bank state
    /// without redundantly zero-filling freshly allocated buffers.
    fn apply_reset_defaults(&mut self) {
        // Canonical 8051 reset SFR values (`P1[2:0] = 0` starts in Bank 0; `P2 = 0` for pdata).
        self.set_sfr_raw(SFR_SP, 0x07);
        self.set_sfr_raw(SFR_P0, 0xFF);
        self.set_sfr_raw(SFR_P1, 0x00);
        self.set_sfr_raw(SFR_P2, 0x00);
        self.set_sfr_raw(SFR_P3, 0xFF);

        // Apply board config MMIO defaults & identity.
        for (&addr, &val) in &self.config.initial_xdata {
            self.xdata[usize::from(addr)] = val;
        }
        self.xdata[usize::from(MMIO_CHIPID1)] = self.config.chip_id_hi;
        self.xdata[usize::from(MMIO_CHIPID2)] = self.config.chip_id_lo;
        self.xdata[usize::from(MMIO_CHIPVER)] = self.config.chip_ver;
        self.xdata[usize::from(MMIO_RSTS)] = self.config.reset_status;

        self.visited_banks.insert(0);
        self.visited_banks_mask = 1u8;
    }

    /// Resets CPU registers, SFRs, and virtual chip identity registers while keeping ROM intact.
    pub fn reset(&mut self) {
        self.iram.fill(0);
        self.sfr.fill(0);
        self.xdata.fill(0);
        self.pc = 0x0000;
        self.boot_ns = 0;
        self.total_instructions = 0;
        self.total_cycles = 0;
        self.active_irq_prio = 0;
        self.irq_inhibit_next = false;
        self.irq_count = 0;
        self.visited_banks.clear();
        self.xram_write_counts.fill(0);
        self.mmio_read_counts.fill(0);
        self.pc_sample_counts.fill(0);
        self.smfi_spi_cmd = 0;
        self.smfi_spi_byte_idx = 0;
        self.smfi_spi_addr = 0;
        self.apply_reset_defaults();
    }

    /// Current code bank selected by `P1[2:0]`.
    #[must_use]
    pub fn current_bank(&self) -> u8 {
        self.sfr_raw(SFR_P1) & 0x07
    }

    /// Current program counter (`0x0000..=0xFFFF`).
    #[must_use]
    pub fn pc(&self) -> u16 {
        self.pc
    }

    /// Current accumulator (`ACC`).
    #[must_use]
    pub fn acc(&self) -> u8 {
        self.sfr_raw(SFR_ACC)
    }

    /// Current `B` register.
    #[must_use]
    pub fn b_reg(&self) -> u8 {
        self.sfr_raw(SFR_B)
    }

    /// Current `DPTR` (`(DPH << 8) | DPL`).
    #[must_use]
    pub fn dptr(&self) -> u16 {
        u16::from_be_bytes([self.sfr_raw(SFR_DPH), self.sfr_raw(SFR_DPL)])
    }

    /// Current `SP`.
    #[must_use]
    pub fn sp(&self) -> u8 {
        self.sfr_raw(SFR_SP)
    }

    /// Current `PSW` with live `P` parity bit synchronized from `ACC`.
    #[must_use]
    pub fn psw(&self) -> u8 {
        let base = self.sfr_raw(SFR_PSW) & !PSW_P;
        let parity = (self.acc().count_ones() & 1) as u8;
        base | parity
    }

    /// Current deterministic monotonic `BootClock` timestamp in nanoseconds.
    #[must_use]
    pub fn boot_ns(&self) -> u64 {
        self.boot_ns
    }

    /// Total executed instructions since reset.
    #[must_use]
    pub fn total_instructions(&self) -> u64 {
        self.total_instructions
    }

    /// Total executed machine cycles since reset.
    #[must_use]
    pub fn total_cycles(&self) -> u64 {
        self.total_cycles
    }

    /// Total serviced hardware timer interrupts.
    #[must_use]
    pub fn irq_count(&self) -> u64 {
        self.irq_count
    }

    /// Set of code banks visited during execution (`0`, `1`, `2`, ...).
    #[must_use]
    pub fn visited_banks(&self) -> &BTreeSet<u8> {
        &self.visited_banks
    }

    /// Reads an XDATA/XRAM/MMIO byte (`0x0000..=0xFFFF`).
    #[must_use]
    pub fn xdata_read(&self, addr: u16) -> u8 {
        self.xdata[usize::from(addr)]
    }

    /// Injects a byte into XDATA/XRAM (`0x0000..=0xFFFF`), e.g. from host ACPI `ECRW`.
    pub fn xdata_write(&mut self, addr: u16, val: u8) {
        self.xdata[usize::from(addr)] = val;
    }

    /// Reads an internal RAM byte (`0x00..=0xFF`).
    #[must_use]
    pub fn iram_read(&self, addr: u8) -> u8 {
        self.iram[usize::from(addr)]
    }

    /// Reads an SFR byte directly (`0x80..=0xFF`). Returns `0` for non-SFR addresses (`< 0x80`).
    #[must_use]
    pub fn sfr_read(&self, addr: u8) -> u8 {
        if addr < 0x80 {
            return 0;
        }
        self.read_sfr(addr)
    }

    /// Counts of writes per EC XRAM address (`0x0400..=0x0FFF`).
    #[must_use]
    pub fn xram_write_counts(&self) -> BTreeMap<u16, u64> {
        let mut out = BTreeMap::new();
        for (idx, &count) in self.xram_write_counts.iter().enumerate() {
            if count > 0 {
                out.insert(0x0400u16 + idx as u16, count);
            }
        }
        out
    }

    /// Top `limit` most frequently polled MMIO addresses (`>= 0x1000`), `(addr, count)`.
    #[must_use]
    pub fn top_mmio_reads(&self, limit: usize) -> Vec<(u16, u64)> {
        let mut items: Vec<(u16, u64)> = self
            .mmio_read_counts
            .iter()
            .enumerate()
            .filter_map(|(idx, &c)| (c > 0).then_some((MMIO_GCTRL_EFLASH_BASE + idx as u16, c)))
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        items.truncate(limit);
        items
    }

    /// Top `limit` most frequently executed `(bank, pc)` addresses, `((bank, pc), count)`.
    #[must_use]
    pub fn top_hot_pcs(&self, limit: usize) -> Vec<((u8, u16), u64)> {
        let mut items: Vec<((u8, u16), u64)> = self
            .pc_sample_counts
            .iter()
            .enumerate()
            .filter_map(|(offset, &count)| {
                if count == 0 {
                    return None;
                }
                let key = if offset < 0x8000 {
                    (0u8, offset as u16)
                } else {
                    let rel = offset - 0x8000;
                    let bank = (rel / 0x8000) as u8;
                    let pc = 0x8000u16 + (rel % 0x8000) as u16;
                    (bank, pc)
                };
                Some((key, count))
            })
            .collect();
        items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        items.truncate(limit);
        items
    }

    /// Executes up to `max_instructions` deterministically, ticking virtual timers & IRQs.
    pub fn step_quantum(&mut self, max_instructions: u64) -> Result<Tier2StepOutcome, Tier2Error> {
        let mut executed_instructions = 0u64;
        let mut executed_cycles = 0u64;
        let mut total_instructions = self.total_instructions;
        let ns_per_cycle = self.config.ns_per_cycle;

        while executed_instructions < max_instructions {
            if self.irq_inhibit_next {
                self.irq_inhibit_next = false;
            } else {
                let ie = self.sfr_raw(SFR_IE);
                if (ie & 0x80) != 0 {
                    let pending = ((self.sfr_raw(SFR_TCON) >> 4) & 0x0A)
                        | ((self.sfr_raw(SFR_T2CON) >> 2) & 0x20);
                    if (ie & pending) != 0 {
                        let irq_cycles = self.maybe_service_interrupts();
                        if irq_cycles > 0 {
                            executed_cycles = executed_cycles.saturating_add(irq_cycles);
                            if (self.sfr_raw(SFR_TCON) & 0x50) != 0
                                || (self.sfr_raw(SFR_T2CON) & 0x04) != 0
                                || (self.sfr_raw(SFR_TMOD) & 0x03) == 3
                            {
                                self.tick_timers(irq_cycles);
                            }
                        }
                    }
                }
            }

            let pc = self.pc;
            let bank = if pc < 0x8000 { 0 } else { self.current_bank() };
            let sample_pc = (total_instructions & 63) == 0;
            let cycles = match self.step_one() {
                Ok(c) => c,
                Err(err) => {
                    self.total_instructions = total_instructions;
                    self.total_cycles = self.total_cycles.saturating_add(executed_cycles);
                    self.boot_ns = self
                        .boot_ns
                        .saturating_add(executed_cycles.saturating_mul(ns_per_cycle));
                    return Err(err);
                }
            };

            if bank != 0 {
                let bank_bit = 1u8 << bank;
                if (self.visited_banks_mask & bank_bit) == 0 {
                    self.visited_banks_mask |= bank_bit;
                    self.visited_banks.insert(bank);
                }
            }
            if sample_pc {
                let code_offset = if pc < 0x8000 {
                    usize::from(pc)
                } else {
                    0x8000usize + usize::from(bank) * 0x8000usize + usize::from(pc - 0x8000)
                };
                if let Some(slot) = self.pc_sample_counts.get_mut(code_offset) {
                    *slot = slot.saturating_add(1);
                }
            }

            executed_instructions = executed_instructions.saturating_add(1);
            total_instructions = total_instructions.saturating_add(1);
            executed_cycles = executed_cycles.saturating_add(cycles);
            if (self.sfr_raw(SFR_TCON) & 0x50) != 0
                || (self.sfr_raw(SFR_T2CON) & 0x04) != 0
                || (self.sfr_raw(SFR_TMOD) & 0x03) == 3
            {
                self.tick_timers(cycles);
            }
        }

        self.total_instructions = total_instructions;
        self.total_cycles = self.total_cycles.saturating_add(executed_cycles);
        self.boot_ns = self
            .boot_ns
            .saturating_add(executed_cycles.saturating_mul(ns_per_cycle));
        Ok(Tier2StepOutcome::QuantumExhausted {
            executed_instructions,
            executed_cycles,
            boot_ns: self.boot_ns,
        })
    }

    #[inline]
    fn sfr_raw(&self, addr: u8) -> u8 {
        self.sfr[usize::from(addr & 0x7F)]
    }

    #[inline]
    fn set_sfr_raw(&mut self, addr: u8, val: u8) {
        self.sfr[usize::from(addr & 0x7F)] = val;
    }

    #[inline]
    fn read_sfr(&self, addr: u8) -> u8 {
        if (addr | 0x80) == SFR_PSW {
            self.psw()
        } else {
            self.sfr_raw(addr)
        }
    }

    #[inline]
    fn write_sfr(&mut self, addr: u8, val: u8) {
        let sfr_addr = addr | 0x80;
        if sfr_addr == SFR_ACC {
            self.set_acc(val);
        } else if sfr_addr == SFR_PSW {
            // `PSW.P` is always derived lazily from `ACC` in `psw()`.
            self.set_sfr_raw(SFR_PSW, val & !PSW_P);
        } else {
            if sfr_addr == SFR_IE || sfr_addr == SFR_IP {
                self.irq_inhibit_next = true;
            }
            self.set_sfr_raw(sfr_addr, val);
        }
    }

    #[inline]
    fn set_acc(&mut self, val: u8) {
        self.set_sfr_raw(SFR_ACC, val);
    }

    #[inline]
    fn set_dptr(&mut self, dptr: u16) {
        let [hi, lo] = dptr.to_be_bytes();
        self.set_sfr_raw(SFR_DPH, hi);
        self.set_sfr_raw(SFR_DPL, lo);
    }

    #[inline]
    fn carry(&self) -> bool {
        (self.sfr_raw(SFR_PSW) & PSW_CY) != 0
    }

    #[inline]
    fn aux_carry(&self) -> bool {
        (self.sfr_raw(SFR_PSW) & PSW_AC) != 0
    }

    #[inline]
    fn set_carry(&mut self, val: bool) {
        let cur = self.sfr_raw(SFR_PSW);
        self.set_sfr_raw(SFR_PSW, if val { cur | PSW_CY } else { cur & !PSW_CY });
    }

    #[inline]
    fn set_psw_arith(&mut self, cy: bool, ac: bool, ov: bool) {
        let mut p = self.sfr_raw(SFR_PSW) & !(PSW_CY | PSW_AC | PSW_OV);
        if cy {
            p |= PSW_CY;
        }
        if ac {
            p |= PSW_AC;
        }
        if ov {
            p |= PSW_OV;
        }
        self.set_sfr_raw(SFR_PSW, p);
    }

    #[inline]
    fn reg_idx(&self, reg: u8) -> usize {
        let bank_bits = (self.sfr_raw(SFR_PSW) >> 3) & 0x03;
        usize::from(bank_bits * 8 + (reg & 0x07))
    }

    #[inline]
    fn read_reg(&self, reg: u8) -> u8 {
        self.iram[self.reg_idx(reg)]
    }

    #[inline]
    fn write_reg(&mut self, reg: u8, val: u8) {
        let idx = self.reg_idx(reg);
        self.iram[idx] = val;
    }

    #[inline]
    fn read_direct(&self, addr: u8) -> u8 {
        if addr < 0x80 {
            self.iram[usize::from(addr)]
        } else {
            self.read_sfr(addr)
        }
    }

    #[inline]
    fn write_direct(&mut self, addr: u8, val: u8) {
        if addr < 0x80 {
            self.iram[usize::from(addr)] = val;
        } else {
            self.write_sfr(addr, val);
        }
    }

    #[inline]
    fn read_bit(&self, bit_addr: u8) -> bool {
        let bit_mask = 1u8 << (bit_addr & 0x07);
        if bit_addr < 0x80 {
            let byte_addr = 0x20u8 + (bit_addr >> 3);
            (self.iram[usize::from(byte_addr)] & bit_mask) != 0
        } else {
            let sfr_addr = bit_addr & 0xF8;
            (self.read_sfr(sfr_addr) & bit_mask) != 0
        }
    }

    #[inline]
    fn write_bit(&mut self, bit_addr: u8, val: bool) {
        let bit_mask = 1u8 << (bit_addr & 0x07);
        if bit_addr < 0x80 {
            let byte_addr = 0x20u8 + (bit_addr >> 3);
            let cur = self.iram[usize::from(byte_addr)];
            self.iram[usize::from(byte_addr)] = if val { cur | bit_mask } else { cur & !bit_mask };
        } else {
            let sfr_addr = bit_addr & 0xF8;
            let cur = self.read_sfr(sfr_addr);
            self.write_sfr(sfr_addr, if val { cur | bit_mask } else { cur & !bit_mask });
        }
    }

    #[inline]
    fn push_u8(&mut self, val: u8) {
        let sp = self.sfr_raw(SFR_SP).wrapping_add(1);
        self.set_sfr_raw(SFR_SP, sp);
        self.iram[usize::from(sp)] = val;
    }

    #[inline]
    fn pop_u8(&mut self) -> u8 {
        let sp = self.sfr_raw(SFR_SP);
        let val = self.iram[usize::from(sp)];
        self.set_sfr_raw(SFR_SP, sp.wrapping_sub(1));
        val
    }

    fn push_pc(&mut self, ret_pc: u16) {
        let [hi, lo] = ret_pc.to_be_bytes();
        self.push_u8(lo);
        self.push_u8(hi);
    }

    fn pop_pc(&mut self) -> u16 {
        let hi = self.pop_u8();
        let lo = self.pop_u8();
        u16::from_be_bytes([hi, lo])
    }

    #[inline]
    fn resolve_code_offset(&self, addr: u16) -> (u8, usize) {
        if addr < 0x8000 {
            (0, usize::from(addr))
        } else {
            let bank = self.current_bank();
            let offset = 0x8000usize + usize::from(bank) * 0x8000usize + usize::from(addr - 0x8000);
            (bank, offset)
        }
    }

    #[inline]
    fn fetch_code_u8(&self, addr: u16) -> Result<u8, Tier2Error> {
        let (bank, file_offset) = self.resolve_code_offset(addr);
        self.rom
            .get(file_offset)
            .copied()
            .ok_or(Tier2Error::FetchOutOfBounds {
                bank,
                pc: addr,
                file_offset,
                rom_len: self.rom.len(),
            })
    }

    fn read_xdata_mmio(&mut self, addr: u16) -> u8 {
        if addr >= MMIO_GCTRL_EFLASH_BASE {
            let slot = &mut self.mmio_read_counts[usize::from(addr - MMIO_GCTRL_EFLASH_BASE)];
            *slot = slot.saturating_add(1);
        }

        if addr == MMIO_ECINDDR {
            // ITE IT5571 SMFI indirect eFlash read / SPI follow mode via ECINDAR0..3 (0x103B..=0x103E).
            let a0 = u32::from(self.xdata[usize::from(MMIO_ECINDAR0)]);
            let a1 = u32::from(self.xdata[usize::from(MMIO_ECINDAR1)]);
            let a2 = u32::from(self.xdata[usize::from(MMIO_ECINDAR2)]);
            let a3 = u32::from(self.xdata[usize::from(MMIO_ECINDAR3)]);
            if (a3 & 0xF0) == 0 && (a2 & 0xF0) == 0 {
                let flash_addr = (a3 << 24) | (a2 << 16) | (a1 << 8) | a0;
                if let Ok(idx) = usize::try_from(flash_addr) {
                    if let Some(&b) = self.rom.get(idx) {
                        return b;
                    }
                }
                return 0xFF;
            }
            // SPI Follow Mode (ECINDAR1 == 0xFD): respond cleanly to RDSR/RDID/READ commands.
            if a1 == 0xFE {
                // CS# deassert via ECINDDR read resets active SPI transaction.
                self.smfi_spi_cmd = 0;
                self.smfi_spi_byte_idx = 0;
                self.smfi_spi_addr = 0;
                return 0xFF;
            }
            if a1 == 0xFD {
                return match self.smfi_spi_cmd {
                    0x05 | 0x35 => 0x00, // SPI RDSR / RDSR2: ready, WIP=0
                    0x9F => {
                        let id_bytes = [0xC8u8, 0x40, 0x12];
                        let idx = usize::from(self.smfi_spi_byte_idx);
                        self.smfi_spi_byte_idx = self.smfi_spi_byte_idx.saturating_add(1);
                        id_bytes.get(idx).copied().unwrap_or(0xFF)
                    }
                    0x0B if self.smfi_spi_byte_idx == 3 => {
                        // JEDEC FAST_READ (0x0B) dummy byte read cycle before data bytes.
                        self.smfi_spi_byte_idx = 4;
                        0xFF
                    }
                    0x03 | 0x0B => {
                        let idx = self.smfi_spi_addr as usize;
                        self.smfi_spi_addr = self.smfi_spi_addr.wrapping_add(1);
                        self.rom.get(idx).copied().unwrap_or(0xFF)
                    }
                    _ => 0x00,
                };
            }
            return 0x00;
        }

        self.xdata[usize::from(addr)]
    }

    fn write_xdata_mmio(&mut self, addr: u16, val: u8) {
        if (0x0400..=0x0FFF).contains(&addr) {
            let slot = &mut self.xram_write_counts[usize::from(addr - 0x0400)];
            *slot = slot.saturating_add(1);
        }

        // Virtual hardware status semantics for ITE IT5571 SMFI / SPI / PMC / SMBus blocks:
        match addr {
            MMIO_CHIPID1 | MMIO_CHIPID2 | MMIO_CHIPVER => {}
            0x103B..=0x103E => {
                self.xdata[usize::from(addr)] = val;
            }
            MMIO_ECINDDR => {
                self.xdata[usize::from(addr)] = val;
                let a1 = self.xdata[usize::from(MMIO_ECINDAR1)];
                let a2 = self.xdata[usize::from(MMIO_ECINDAR2)];
                let a3 = self.xdata[usize::from(MMIO_ECINDAR3)];
                let follow_mode = (a3 & 0xF0) != 0 || (a2 & 0xF0) != 0;
                if follow_mode {
                    if a1 == 0xFE {
                        // CS deassert / transaction reset.
                        self.smfi_spi_cmd = 0;
                        self.smfi_spi_byte_idx = 0;
                        self.smfi_spi_addr = 0;
                    } else if a1 == 0xFD {
                        if self.smfi_spi_cmd == 0 {
                            self.smfi_spi_cmd = val;
                            self.smfi_spi_byte_idx = 0;
                            self.smfi_spi_addr = 0;
                        } else if matches!(self.smfi_spi_cmd, 0x03 | 0x0B)
                            && self.smfi_spi_byte_idx < 3
                        {
                            self.smfi_spi_addr = (self.smfi_spi_addr << 8) | u32::from(val);
                            self.smfi_spi_byte_idx = self.smfi_spi_byte_idx.saturating_add(1);
                        } else if self.smfi_spi_cmd == 0x0B && self.smfi_spi_byte_idx == 3 {
                            // Dummy write cycle for JEDEC FAST_READ (0x0B).
                            self.smfi_spi_byte_idx = 4;
                        }
                    }
                }
            }
            _ => {
                self.xdata[usize::from(addr)] = val;
            }
        }
    }

    fn add_to_acc(&mut self, val: u8, with_carry: bool) {
        let a = self.acc();
        let cy_in = u8::from(with_carry && self.carry());
        let sum16 = u16::from(a) + u16::from(val) + u16::from(cy_in);
        let res = (sum16 & 0xFF) as u8;
        let new_cy = sum16 > 0xFF;
        let new_ac = (a & 0x0F) + (val & 0x0F) + cy_in > 0x0F;
        let new_ov = (!(a ^ val) & (a ^ res) & 0x80) != 0;
        self.set_acc(res);
        self.set_psw_arith(new_cy, new_ac, new_ov);
    }

    fn subb_from_acc(&mut self, val: u8) {
        let a = self.acc();
        let cy_in = u8::from(self.carry());
        let diff16 = i16::from(a) - i16::from(val) - i16::from(cy_in);
        let res = a.wrapping_sub(val).wrapping_sub(cy_in);
        let new_cy = diff16 < 0;
        let new_ac = (a & 0x0F) < ((val & 0x0F) + cy_in);
        let new_ov = ((a ^ val) & (a ^ res) & 0x80) != 0;
        self.set_acc(res);
        self.set_psw_arith(new_cy, new_ac, new_ov);
    }

    #[inline]
    fn apply_rel(next_pc: u16, rel: u8) -> u16 {
        next_pc.wrapping_add_signed(i16::from(rel.cast_signed()))
    }

    fn tick_timers(&mut self, cycles: u64) {
        let delta = u16::try_from(cycles).unwrap_or(u16::MAX);
        let tcon = self.sfr_raw(SFR_TCON);
        let tmod = self.sfr_raw(SFR_TMOD);
        let t0_mode = tmod & 0x03;

        // Timer 0 (TR0 = TCON.4, C/T0 = TMOD.2 must be 0 for internal clock).
        if (tcon & 0x10) != 0 && (tmod & 0x04) == 0 {
            match t0_mode {
                0 => {
                    let combined = (u16::from(self.sfr_raw(SFR_TH0)) << 5)
                        | u16::from(self.sfr_raw(SFR_TL0) & 0x1F);
                    let next = combined + delta;
                    if next >= 0x2000 {
                        self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x20);
                    }
                    let wrapped = next & 0x1FFF;
                    self.set_sfr_raw(SFR_TH0, (wrapped >> 5) as u8);
                    self.set_sfr_raw(SFR_TL0, (wrapped & 0x1F) as u8);
                }
                1 => {
                    let cur = u16::from_be_bytes([self.sfr_raw(SFR_TH0), self.sfr_raw(SFR_TL0)]);
                    let (next, overflow) = cur.overflowing_add(delta);
                    if overflow {
                        self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x20);
                    }
                    let [hi, lo] = next.to_be_bytes();
                    self.set_sfr_raw(SFR_TH0, hi);
                    self.set_sfr_raw(SFR_TL0, lo);
                }
                2 => {
                    let mut tl0 = u16::from(self.sfr_raw(SFR_TL0)) + delta;
                    let reload = u16::from(self.sfr_raw(SFR_TH0));
                    while tl0 > 0xFF {
                        self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x20);
                        tl0 = (tl0 - 256) + reload;
                    }
                    self.set_sfr_raw(SFR_TL0, tl0 as u8);
                }
                _ => {
                    // Mode 3: TL0 runs as an independent 8-bit timer using TR0/TF0.
                    let mut tl0 = u16::from(self.sfr_raw(SFR_TL0)) + delta;
                    if tl0 > 0xFF {
                        self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x20);
                        tl0 &= 0xFF;
                    }
                    self.set_sfr_raw(SFR_TL0, tl0 as u8);
                }
            }
        }

        // Timer 0 Mode 3 split-timer: TH0 runs under TR1 (TCON.6) and sets TF1 (TCON.7).
        if t0_mode == 3 && (tcon & 0x40) != 0 {
            let mut th0 = u16::from(self.sfr_raw(SFR_TH0)) + delta;
            if th0 > 0xFF {
                self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x80);
                th0 &= 0xFF;
            }
            self.set_sfr_raw(SFR_TH0, th0 as u8);
        }

        // Per MCS-51 spec, when Timer 0 is in Mode 3, Timer 1 still runs freely in Modes 0/1/2
        // (without TR1 gating or TF1 flag setting, typically as UART baud-rate generator).
        let t1_runs = if t0_mode == 3 {
            (tmod & 0x40) == 0 && ((tmod >> 4) & 0x03) != 3
        } else {
            (tcon & 0x40) != 0 && (tmod & 0x40) == 0
        };
        let t1_sets_tf1 = t0_mode != 3;
        if t1_runs {
            // Timer 1 (TR1 = TCON.6, C/T1 = TMOD.6 must be 0 for internal clock).
            let mode = (tmod >> 4) & 0x03;
            match mode {
                0 => {
                    let combined = (u16::from(self.sfr_raw(SFR_TH1)) << 5)
                        | u16::from(self.sfr_raw(SFR_TL1) & 0x1F);
                    let next = combined + delta;
                    if next >= 0x2000 && t1_sets_tf1 {
                        self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x80);
                    }
                    let wrapped = next & 0x1FFF;
                    self.set_sfr_raw(SFR_TH1, (wrapped >> 5) as u8);
                    self.set_sfr_raw(SFR_TL1, (wrapped & 0x1F) as u8);
                }
                1 => {
                    let cur = u16::from_be_bytes([self.sfr_raw(SFR_TH1), self.sfr_raw(SFR_TL1)]);
                    let (next, overflow) = cur.overflowing_add(delta);
                    if overflow && t1_sets_tf1 {
                        self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x80);
                    }
                    let [hi, lo] = next.to_be_bytes();
                    self.set_sfr_raw(SFR_TH1, hi);
                    self.set_sfr_raw(SFR_TL1, lo);
                }
                2 => {
                    let mut tl1 = u16::from(self.sfr_raw(SFR_TL1)) + delta;
                    let reload = u16::from(self.sfr_raw(SFR_TH1));
                    while tl1 > 0xFF {
                        if t1_sets_tf1 {
                            self.set_sfr_raw(SFR_TCON, self.sfr_raw(SFR_TCON) | 0x80);
                        }
                        tl1 = (tl1 - 256) + reload;
                    }
                    self.set_sfr_raw(SFR_TL1, tl1 as u8);
                }
                _ => {}
            }
        }

        // Timer 2 (TR2 = T2CON.2, C/T2 = T2CON.1 must be 0 for internal clock).
        let t2con = self.sfr_raw(SFR_T2CON);
        if (t2con & 0x04) != 0 && (t2con & 0x02) == 0 {
            let cur = u16::from_be_bytes([self.sfr_raw(SFR_TH2), self.sfr_raw(SFR_TL2)]);
            let (next, overflow) = cur.overflowing_add(delta);
            if overflow {
                // Only set TF2 when not in UART baud-rate generator mode (RCLK=0x20 | TCLK=0x10).
                if (t2con & 0x30) == 0 {
                    self.set_sfr_raw(SFR_T2CON, self.sfr_raw(SFR_T2CON) | 0x80);
                }
                // CP/RL2 (T2CON.0 == 1) selects 16-bit capture mode only when not in UART
                // baud-rate generator mode (RCLK=0x20 | TCLK=0x10 forces auto-reload).
                let final_val = if (t2con & 0x30) == 0 && (t2con & 0x01) != 0 {
                    next
                } else {
                    let reload =
                        u16::from_be_bytes([self.sfr_raw(SFR_RCAP2H), self.sfr_raw(SFR_RCAP2L)]);
                    let mut rem = next;
                    loop {
                        let (sum, ov2) = reload.overflowing_add(rem);
                        if !ov2 {
                            break sum;
                        }
                        rem = sum;
                    }
                };
                let [hi, lo] = final_val.to_be_bytes();
                self.set_sfr_raw(SFR_TH2, hi);
                self.set_sfr_raw(SFR_TL2, lo);
            } else {
                let [hi, lo] = next.to_be_bytes();
                self.set_sfr_raw(SFR_TH2, hi);
                self.set_sfr_raw(SFR_TL2, lo);
            }
        }
    }

    fn maybe_service_interrupts(&mut self) -> u64 {
        if self.irq_inhibit_next {
            self.irq_inhibit_next = false;
            return 0;
        }
        let ie = self.sfr_raw(SFR_IE);
        // EA (IE.7) must be set.
        if (ie & 0x80) == 0 {
            return 0;
        }
        let ip = self.sfr_raw(SFR_IP);
        let tcon = self.sfr_raw(SFR_TCON);
        let t2con = self.sfr_raw(SFR_T2CON);

        // Two-level MCS-51 interrupt priority arbitration (bit 1 = high, bit 0 = low).
        // High-priority sources can preempt low-priority ISRs; same/lower priority cannot.
        for prio_high in [true, false] {
            let prio_bit = if prio_high { 0x02u8 } else { 0x01u8 };
            if prio_high {
                if (self.active_irq_prio & 0x02) != 0 {
                    continue;
                }
            } else if self.active_irq_prio != 0 {
                continue;
            }

            if (ie & 0x02) != 0 && (tcon & 0x20) != 0 && (((ip & 0x02) != 0) == prio_high) {
                self.set_sfr_raw(SFR_TCON, tcon & !0x20);
                self.push_pc(self.pc);
                self.pc = 0x000B;
                self.active_irq_prio |= prio_bit;
                self.irq_count = self.irq_count.saturating_add(1);
                return 2;
            }
            if (ie & 0x08) != 0 && (tcon & 0x80) != 0 && (((ip & 0x08) != 0) == prio_high) {
                self.set_sfr_raw(SFR_TCON, tcon & !0x80);
                self.push_pc(self.pc);
                self.pc = 0x001B;
                self.active_irq_prio |= prio_bit;
                self.irq_count = self.irq_count.saturating_add(1);
                return 2;
            }
            if (ie & 0x20) != 0 && (t2con & 0x80) != 0 && (((ip & 0x20) != 0) == prio_high) {
                self.push_pc(self.pc);
                self.pc = 0x002B;
                self.active_irq_prio |= prio_bit;
                self.irq_count = self.irq_count.saturating_add(1);
                return 2;
            }
        }
        0
    }

    fn step_one(&mut self) -> Result<u64, Tier2Error> {
        let pc = self.pc;
        let opcode = self.fetch_code_u8(pc)?;

        match opcode {
            // NOP
            0x00 => {
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // AJMP addr11 (page bits encoded in opcode bits 7..5)
            0x01 | 0x21 | 0x41 | 0x61 | 0x81 | 0xA1 | 0xC1 | 0xE1 => {
                let low = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                let hi = u16::from((opcode >> 5) & 0x07) << 8;
                self.pc = (next & 0xF800) | hi | u16::from(low);
                Ok(2)
            }
            // LJMP addr16
            0x02 => {
                let hi = self.fetch_code_u8(pc.wrapping_add(1))?;
                let lo = self.fetch_code_u8(pc.wrapping_add(2))?;
                self.pc = u16::from_be_bytes([hi, lo]);
                Ok(2)
            }
            // RR A
            0x03 => {
                let a = self.acc();
                self.set_acc(a.rotate_right(1));
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // INC A
            0x04 => {
                self.set_acc(self.acc().wrapping_add(1));
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // INC direct
            0x05 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir).wrapping_add(1);
                self.write_direct(dir, val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // INC @R0..@R1
            0x06 | 0x07 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                self.iram[addr] = self.iram[addr].wrapping_add(1);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // INC R0..R7
            0x08..=0x0F => {
                let r = opcode - 0x08;
                let v = self.read_reg(r).wrapping_add(1);
                self.write_reg(r, v);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JBC bit, rel
            0x10 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                if self.read_bit(bit) {
                    self.write_bit(bit, false);
                    self.pc = Self::apply_rel(next, rel);
                } else {
                    self.pc = next;
                }
                Ok(2)
            }
            // ACALL addr11
            0x11 | 0x31 | 0x51 | 0x71 | 0x91 | 0xB1 | 0xD1 | 0xF1 => {
                let low = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.push_pc(next);
                let hi = u16::from((opcode >> 5) & 0x07) << 8;
                self.pc = (next & 0xF800) | hi | u16::from(low);
                Ok(2)
            }
            // LCALL addr16
            0x12 => {
                let hi = self.fetch_code_u8(pc.wrapping_add(1))?;
                let lo = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                self.push_pc(next);
                self.pc = u16::from_be_bytes([hi, lo]);
                Ok(2)
            }
            // RRC A
            0x13 => {
                let a = self.acc();
                let old_cy = u8::from(self.carry()) << 7;
                self.set_carry((a & 0x01) != 0);
                self.set_acc((a >> 1) | old_cy);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // DEC A
            0x14 => {
                self.set_acc(self.acc().wrapping_sub(1));
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // DEC direct
            0x15 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir).wrapping_sub(1);
                self.write_direct(dir, val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // DEC @R0..@R1
            0x16 | 0x17 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                self.iram[addr] = self.iram[addr].wrapping_sub(1);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // DEC R0..R7
            0x18..=0x1F => {
                let r = opcode - 0x18;
                let v = self.read_reg(r).wrapping_sub(1);
                self.write_reg(r, v);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JB bit, rel
            0x20 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                self.pc = if self.read_bit(bit) {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // RET
            0x22 => {
                self.pc = self.pop_pc();
                Ok(2)
            }
            // RL A
            0x23 => {
                let a = self.acc();
                self.set_acc(a.rotate_left(1));
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ADD A, #imm8
            0x24 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.add_to_acc(imm, false);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ADD A, direct
            0x25 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.add_to_acc(val, false);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ADD A, @R0..@R1
            0x26 | 0x27 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.add_to_acc(val, false);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ADD A, R0..R7
            0x28..=0x2F => {
                let val = self.read_reg(opcode - 0x28);
                self.add_to_acc(val, false);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JNB bit, rel
            0x30 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                self.pc = if !self.read_bit(bit) {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // RETI
            0x32 => {
                self.pc = self.pop_pc();
                if (self.active_irq_prio & 0x02) != 0 {
                    self.active_irq_prio &= !0x02;
                } else {
                    self.active_irq_prio &= !0x01;
                }
                self.irq_inhibit_next = true;
                Ok(2)
            }
            // RLC A
            0x33 => {
                let a = self.acc();
                let old_cy = u8::from(self.carry());
                self.set_carry((a & 0x80) != 0);
                self.set_acc((a << 1) | old_cy);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ADDC A, #imm8
            0x34 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.add_to_acc(imm, true);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ADDC A, direct
            0x35 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.add_to_acc(val, true);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ADDC A, @R0..@R1
            0x36 | 0x37 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.add_to_acc(val, true);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ADDC A, R0..R7
            0x38..=0x3F => {
                let val = self.read_reg(opcode - 0x38);
                self.add_to_acc(val, true);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JC rel
            0x40 => {
                let rel = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if self.carry() {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // ORL direct, A
            0x42 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let res = self.read_direct(dir) | self.acc();
                self.write_direct(dir, res);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ORL direct, #imm8
            0x43 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let imm = self.fetch_code_u8(pc.wrapping_add(2))?;
                let res = self.read_direct(dir) | imm;
                self.write_direct(dir, res);
                self.pc = pc.wrapping_add(3);
                Ok(2)
            }
            // ORL A, #imm8
            0x44 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.set_acc(self.acc() | imm);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ORL A, direct
            0x45 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.set_acc(self.acc() | val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ORL A, @R0..@R1
            0x46 | 0x47 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.set_acc(self.acc() | val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ORL A, R0..R7
            0x48..=0x4F => {
                let val = self.read_reg(opcode - 0x48);
                self.set_acc(self.acc() | val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JNC rel
            0x50 => {
                let rel = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if !self.carry() {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // ANL direct, A
            0x52 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let res = self.read_direct(dir) & self.acc();
                self.write_direct(dir, res);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ANL direct, #imm8
            0x53 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let imm = self.fetch_code_u8(pc.wrapping_add(2))?;
                let res = self.read_direct(dir) & imm;
                self.write_direct(dir, res);
                self.pc = pc.wrapping_add(3);
                Ok(2)
            }
            // ANL A, #imm8
            0x54 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.set_acc(self.acc() & imm);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ANL A, direct
            0x55 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.set_acc(self.acc() & val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // ANL A, @R0..@R1
            0x56 | 0x57 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.set_acc(self.acc() & val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ANL A, R0..R7
            0x58..=0x5F => {
                let val = self.read_reg(opcode - 0x58);
                self.set_acc(self.acc() & val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JZ rel
            0x60 => {
                let rel = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if self.acc() == 0 {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // XRL direct, A
            0x62 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let res = self.read_direct(dir) ^ self.acc();
                self.write_direct(dir, res);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // XRL direct, #imm8
            0x63 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let imm = self.fetch_code_u8(pc.wrapping_add(2))?;
                let res = self.read_direct(dir) ^ imm;
                self.write_direct(dir, res);
                self.pc = pc.wrapping_add(3);
                Ok(2)
            }
            // XRL A, #imm8
            0x64 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.set_acc(self.acc() ^ imm);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // XRL A, direct
            0x65 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.set_acc(self.acc() ^ val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // XRL A, @R0..@R1
            0x66 | 0x67 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.set_acc(self.acc() ^ val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // XRL A, R0..R7
            0x68..=0x6F => {
                let val = self.read_reg(opcode - 0x68);
                self.set_acc(self.acc() ^ val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // JNZ rel
            0x70 => {
                let rel = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if self.acc() != 0 {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // ORL C, bit
            0x72 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let b = self.read_bit(bit);
                self.set_carry(self.carry() || b);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // JMP @A+DPTR
            0x73 => {
                self.pc = self.dptr().wrapping_add(u16::from(self.acc()));
                Ok(2)
            }
            // MOV A, #imm8
            0x74 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.set_acc(imm);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // MOV direct, #imm8
            0x75 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let imm = self.fetch_code_u8(pc.wrapping_add(2))?;
                self.write_direct(dir, imm);
                self.pc = pc.wrapping_add(3);
                Ok(2)
            }
            // MOV @R0..@R1, #imm8
            0x76 | 0x77 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                let addr = usize::from(self.read_reg(opcode & 0x01));
                self.iram[addr] = imm;
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // MOV R0..R7, #imm8
            0x78..=0x7F => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.write_reg(opcode - 0x78, imm);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // SJMP rel
            0x80 => {
                let rel = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.pc = Self::apply_rel(pc.wrapping_add(2), rel);
                Ok(2)
            }
            // ANL C, bit
            0x82 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let b = self.read_bit(bit);
                self.set_carry(self.carry() && b);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // MOVC A, @A+PC
            0x83 => {
                let target = pc.wrapping_add(1).wrapping_add(u16::from(self.acc()));
                let val = self.fetch_code_u8(target)?;
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // DIV AB
            0x84 => {
                let a = self.acc();
                let b = self.b_reg();
                if let (Some(q), Some(r)) = (a.checked_div(b), a.checked_rem(b)) {
                    self.set_acc(q);
                    self.set_sfr_raw(SFR_B, r);
                    let cur = self.sfr_raw(SFR_PSW);
                    self.set_sfr_raw(SFR_PSW, cur & !(PSW_CY | PSW_OV));
                } else {
                    let cur = self.sfr_raw(SFR_PSW);
                    self.set_sfr_raw(SFR_PSW, (cur & !PSW_CY) | PSW_OV);
                }
                self.pc = pc.wrapping_add(1);
                Ok(4)
            }
            // MOV direct_dst, direct_src (byte1=src, byte2=dst!)
            0x85 => {
                let src = self.fetch_code_u8(pc.wrapping_add(1))?;
                let dst = self.fetch_code_u8(pc.wrapping_add(2))?;
                let val = self.read_direct(src);
                self.write_direct(dst, val);
                self.pc = pc.wrapping_add(3);
                Ok(2)
            }
            // MOV direct, @R0..@R1
            0x86 | 0x87 => {
                let dst = self.fetch_code_u8(pc.wrapping_add(1))?;
                let src_addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[src_addr];
                self.write_direct(dst, val);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // MOV direct, R0..R7
            0x88..=0x8F => {
                let dst = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_reg(opcode - 0x88);
                self.write_direct(dst, val);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // MOV DPTR, #imm16
            0x90 => {
                let hi = self.fetch_code_u8(pc.wrapping_add(1))?;
                let lo = self.fetch_code_u8(pc.wrapping_add(2))?;
                self.set_dptr(u16::from_be_bytes([hi, lo]));
                self.pc = pc.wrapping_add(3);
                Ok(2)
            }
            // MOV bit, C
            0x92 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let cy = self.carry();
                self.write_bit(bit, cy);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // MOVC A, @A+DPTR
            0x93 => {
                let target = self.dptr().wrapping_add(u16::from(self.acc()));
                let val = self.fetch_code_u8(target)?;
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // SUBB A, #imm8
            0x94 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.subb_from_acc(imm);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // SUBB A, direct
            0x95 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.subb_from_acc(val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // SUBB A, @R0..@R1
            0x96 | 0x97 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.subb_from_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // SUBB A, R0..R7
            0x98..=0x9F => {
                let val = self.read_reg(opcode - 0x98);
                self.subb_from_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // ORL C, /bit
            0xA0 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let b = !self.read_bit(bit);
                self.set_carry(self.carry() || b);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // MOV C, bit
            0xA2 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let b = self.read_bit(bit);
                self.set_carry(b);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // INC DPTR
            0xA3 => {
                self.set_dptr(self.dptr().wrapping_add(1));
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // MUL AB
            0xA4 => {
                let prod = u16::from(self.acc()) * u16::from(self.b_reg());
                self.set_acc((prod & 0xFF) as u8);
                self.set_sfr_raw(SFR_B, (prod >> 8) as u8);
                let cur = self.sfr_raw(SFR_PSW) & !(PSW_CY | PSW_OV);
                self.set_sfr_raw(SFR_PSW, if prod > 255 { cur | PSW_OV } else { cur });
                self.pc = pc.wrapping_add(1);
                Ok(4)
            }
            // Reserved illegal 8051 opcode (fail-closed)
            0xA5 => {
                let bank = if pc < 0x8000 { 0 } else { self.current_bank() };
                Err(Tier2Error::IllegalOpcode { bank, pc, opcode })
            }
            // MOV @R0..@R1, direct
            0xA6 | 0xA7 => {
                let src = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(src);
                let dst_addr = usize::from(self.read_reg(opcode & 0x01));
                self.iram[dst_addr] = val;
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // MOV R0..R7, direct
            0xA8..=0xAF => {
                let src = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(src);
                self.write_reg(opcode - 0xA8, val);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // ANL C, /bit
            0xB0 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let b = !self.read_bit(bit);
                self.set_carry(self.carry() && b);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // CPL bit
            0xB2 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                let b = self.read_bit(bit);
                self.write_bit(bit, !b);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // CPL C
            0xB3 => {
                self.set_carry(!self.carry());
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // CJNE A, #imm8, rel
            0xB4 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                let a = self.acc();
                self.set_carry(a < imm);
                self.pc = if a != imm {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // CJNE A, direct, rel
            0xB5 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                let val = self.read_direct(dir);
                let a = self.acc();
                self.set_carry(a < val);
                self.pc = if a != val {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // CJNE @R0..@R1, #imm8, rel
            0xB6 | 0xB7 => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                let val = self.iram[usize::from(self.read_reg(opcode & 0x01))];
                self.set_carry(val < imm);
                self.pc = if val != imm {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // CJNE R0..R7, #imm8, rel
            0xB8..=0xBF => {
                let imm = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                let val = self.read_reg(opcode - 0xB8);
                self.set_carry(val < imm);
                self.pc = if val != imm {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // PUSH direct: MCS-51 increments SP before reading direct (so PUSH SP pushes SP+1)
            0xC0 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let sp = self.sfr_raw(SFR_SP).wrapping_add(1);
                self.set_sfr_raw(SFR_SP, sp);
                let val = self.read_direct(dir);
                self.iram[usize::from(sp)] = val;
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // CLR bit
            0xC2 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.write_bit(bit, false);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // CLR C
            0xC3 => {
                self.set_carry(false);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // SWAP A
            0xC4 => {
                let a = self.acc();
                self.set_acc(a.rotate_left(4));
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // XCH A, direct
            0xC5 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                let a = self.acc();
                self.write_direct(dir, a);
                self.set_acc(val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // XCH A, @R0..@R1
            0xC6 | 0xC7 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.iram[addr] = self.acc();
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // XCH A, R0..R7
            0xC8..=0xCF => {
                let r = opcode - 0xC8;
                let val = self.read_reg(r);
                let a = self.acc();
                self.write_reg(r, a);
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // POP direct
            0xD0 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.pop_u8();
                self.write_direct(dir, val);
                self.pc = pc.wrapping_add(2);
                Ok(2)
            }
            // SETB bit
            0xD2 => {
                let bit = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.write_bit(bit, true);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // SETB C
            0xD3 => {
                self.set_carry(true);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // DA A
            0xD4 => {
                let mut a = self.acc();
                let mut cy = self.carry();
                let ac = self.aux_carry();
                if (a & 0x0F) > 9 || ac {
                    let (next, c) = a.overflowing_add(0x06);
                    a = next;
                    cy |= c;
                }
                if (a >> 4) > 9 || cy {
                    let (next, c) = a.overflowing_add(0x60);
                    a = next;
                    cy |= c;
                }
                self.set_acc(a);
                self.set_carry(cy);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // DJNZ direct, rel
            0xD5 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_code_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                let val = self.read_direct(dir).wrapping_sub(1);
                self.write_direct(dir, val);
                self.pc = if val != 0 {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // XCHD A, @R0..@R1
            0xD6 | 0xD7 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let a = self.acc();
                let m = self.iram[addr];
                self.set_acc((a & 0xF0) | (m & 0x0F));
                self.iram[addr] = (m & 0xF0) | (a & 0x0F);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // DJNZ R0..R7, rel
            0xD8..=0xDF => {
                let r = opcode - 0xD8;
                let rel = self.fetch_code_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                let val = self.read_reg(r).wrapping_sub(1);
                self.write_reg(r, val);
                self.pc = if val != 0 {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok(2)
            }
            // MOVX A, @DPTR
            0xE0 => {
                let addr = self.dptr();
                let val = self.read_xdata_mmio(addr);
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // MOVX A, @R0..@R1
            0xE2 | 0xE3 => {
                let hi = self.sfr_raw(SFR_P2);
                let lo = self.read_reg(opcode & 0x01);
                let addr = u16::from_be_bytes([hi, lo]);
                let val = self.read_xdata_mmio(addr);
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // CLR A
            0xE4 => {
                self.set_acc(0);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // MOV A, direct
            0xE5 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                let val = self.read_direct(dir);
                self.set_acc(val);
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // MOV A, @R0..@R1
            0xE6 | 0xE7 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                let val = self.iram[addr];
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // MOV A, R0..R7
            0xE8..=0xEF => {
                let val = self.read_reg(opcode - 0xE8);
                self.set_acc(val);
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // MOVX @DPTR, A
            0xF0 => {
                let addr = self.dptr();
                let a = self.acc();
                self.write_xdata_mmio(addr, a);
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // MOVX @R0..@R1, A
            0xF2 | 0xF3 => {
                let hi = self.sfr_raw(SFR_P2);
                let lo = self.read_reg(opcode & 0x01);
                let addr = u16::from_be_bytes([hi, lo]);
                let a = self.acc();
                self.write_xdata_mmio(addr, a);
                self.pc = pc.wrapping_add(1);
                Ok(2)
            }
            // CPL A
            0xF4 => {
                self.set_acc(!self.acc());
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // MOV direct, A
            0xF5 => {
                let dir = self.fetch_code_u8(pc.wrapping_add(1))?;
                self.write_direct(dir, self.acc());
                self.pc = pc.wrapping_add(2);
                Ok(1)
            }
            // MOV @R0..@R1, A
            0xF6 | 0xF7 => {
                let addr = usize::from(self.read_reg(opcode & 0x01));
                self.iram[addr] = self.acc();
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
            // MOV R0..R7, A
            0xF8..=0xFF => {
                self.write_reg(opcode - 0xF8, self.acc());
                self.pc = pc.wrapping_add(1);
                Ok(1)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alu_bcd_mul_div_mov_direct_and_bits_work() {
        // Synthetic clean-room program exercising:
        // - MOV R0, #0x29; MOV A, #0x18; ADD A, R0; DA A => 0x47
        // - MUL AB (0x0A * 0x32 = 0x01F4 -> A=0xF4, B=0x01, OV=1)
        // - DIV AB (0x64 / 0x09 = 11 rem 1)
        // - MOV 0x31, 0x30 (0x85 0x30 0x31)
        // - SETB 0x02 (bit 2 of 0x20), MOV C, 0x02, JBC 0x02, $+2
        let rom = vec![
            0x78, 0x29, // MOV R0, #0x29
            0x74, 0x18, // MOV A, #0x18
            0x28, // ADD A, R0 -> 0x41, AC=1
            0xD4, // DA A -> 0x47
            0xF5, 0x30, // MOV 0x30, A
            0x85, 0x30, 0x31, // MOV 0x31, 0x30 (src=0x30, dst=0x31)
            0x74, 0x0A, // MOV A, #10
            0x75, SFR_B, 0x32, // MOV B, #50
            0xA4, // MUL AB -> A=0xF4, B=0x01
            0xF5, 0x32, // MOV 0x32, A
            0x85, SFR_B, 0x33, // MOV 0x33, B
            0x74, 0x64, // MOV A, #100
            0x75, SFR_B, 0x09, // MOV B, #9
            0x84, // DIV AB -> A=11, B=1
            0xF5, 0x34, // MOV 0x34, A
            0x85, SFR_B, 0x35, // MOV 0x35, B
            0xD2, 0x02, // SETB 0x02 (iram[0x20] |= 0x04)
            0xA2, 0x02, // MOV C, 0x02 (PSW.CY = 1)
            0x10, 0x02, 0x03, // JBC 0x02, +3 (clears bit 2 and jumps over sentinel write)
            0x75, 0x36, 0xEE, // sentinel (must be skipped by JBC)
            0x80, 0xFE, // SJMP $
        ];
        let mut vm = Tier2It5571Vm::from_rom(rom, It5571BoardConfig::it5571_virtual()).expect("vm");
        vm.step_quantum(40).expect("step");

        assert_eq!(vm.iram_read(0x30), 0x47);
        assert_eq!(vm.iram_read(0x31), 0x47);
        assert_eq!(vm.iram_read(0x32), 0xF4);
        assert_eq!(vm.iram_read(0x33), 0x01);
        assert_eq!(vm.iram_read(0x34), 11);
        assert_eq!(vm.iram_read(0x35), 1);
        assert_eq!(
            vm.iram_read(0x36),
            0x00,
            "JBC must jump over sentinel write"
        );
        assert_eq!(vm.iram_read(0x20), 0x00);
        assert_ne!(vm.psw() & PSW_CY, 0, "MOV C, 0x02 must set PSW.CY");
        assert_eq!(vm.psw() & PSW_P, (11u8.count_ones() & 1) as u8);
    }

    #[test]
    fn keil_p1_banking_and_eflash_indirect_read_work() {
        // Construct a 128 KiB synthetic ROM (common + bank0 + bank1 + bank2).
        let mut rom = vec![0x00u8; 128 * 1024];
        // Common @ 0x0000:
        //   Read chip ID 0x2000..=0x2002 -> write XRAM 0x0450..=0x0452
        //   Call bank 0 @ 0x8000 -> call bank 1 @ 0x8000 -> call bank 2 @ 0x8000
        //   Indirect eFlash read offset 0x10555 (bank 1 test byte) -> write XRAM 0x0455
        //   SJMP $
        let common = [
            0x90, 0x20, 0x00, 0xE0, 0x90, 0x04, 0x51, 0xF0, // 0x2000 -> 0x0451 (0x55)
            0x90, 0x20, 0x01, 0xE0, 0x90, 0x04, 0x50, 0xF0, // 0x2001 -> 0x0450 (0x71)
            0x90, 0x20, 0x02, 0xE0, 0x90, 0x04, 0x52, 0xF0, // 0x2002 -> 0x0452 (0x07)
            0x75, SFR_P1, 0x00, 0x12, 0x80, 0x00, // Bank 0 LCALL 0x8000
            0x75, SFR_P1, 0x01, 0x12, 0x80, 0x00, // Bank 1 LCALL 0x8000
            0x75, SFR_P1, 0x02, 0x12, 0x80, 0x00, // Bank 2 LCALL 0x8000
            0x90, 0x10, 0x3B, 0x74, 0x55, 0xF0, // ECINDAR0 = 0x55
            0x90, 0x10, 0x3C, 0x74, 0x05, 0xF0, // ECINDAR1 = 0x05
            0x90, 0x10, 0x3D, 0x74, 0x01, 0xF0, // ECINDAR2 = 0x01 (0x10555)
            0x90, 0x10, 0x3E, 0xE4, 0xF0, // ECINDAR3 = 0x00
            0x90, 0x10, 0x3F, 0xE0, // read ECINDDR
            0x90, 0x04, 0x55, 0xF0, // write 0x0455
            0x80, 0xFE, // SJMP $
        ];
        rom[..common.len()].copy_from_slice(&common);

        // Bank 0 @ file 0x08000 (PC 0x8000): write 0xA0 to XRAM 0x0460, RET
        rom[0x08000..0x08007].copy_from_slice(&[0x90, 0x04, 0x60, 0x74, 0xA0, 0xF0, 0x22]);
        // Bank 1 @ file 0x10000 (PC 0x8000): write 0xB1 to XRAM 0x0461, RET
        rom[0x10000..0x10007].copy_from_slice(&[0x90, 0x04, 0x61, 0x74, 0xB1, 0xF0, 0x22]);
        // Bank 2 @ file 0x18000 (PC 0x8000): write 0xC2 to XRAM 0x0462, RET
        rom[0x18000..0x18007].copy_from_slice(&[0x90, 0x04, 0x62, 0x74, 0xC2, 0xF0, 0x22]);
        rom[0x10555] = 0x5C;

        let mut vm = Tier2It5571Vm::from_rom(rom, It5571BoardConfig::it5571_virtual()).expect("vm");
        vm.step_quantum(120).expect("step");

        assert_eq!(vm.xdata_read(0x0450), 0x71);
        assert_eq!(vm.xdata_read(0x0451), 0x55);
        assert_eq!(vm.xdata_read(0x0452), 0x07);
        assert_eq!(vm.xdata_read(0x0460), 0xA0);
        assert_eq!(vm.xdata_read(0x0461), 0xB1);
        assert_eq!(vm.xdata_read(0x0462), 0xC2);
        assert_eq!(vm.xdata_read(0x0455), 0x5C);
        assert!(vm.visited_banks().contains(&0));
        assert!(vm.visited_banks().contains(&1));
        assert!(vm.visited_banks().contains(&2));
    }

    #[test]
    fn timer0_interrupt_and_reti_dispatch_work() {
        let mut rom = vec![0x00u8; 64];
        // 0x0000: LJMP 0x0020
        rom[0..3].copy_from_slice(&[0x02, 0x00, 0x20]);
        // 0x000B (Timer0 ISR): INC 0x40; RETI
        rom[0x0B..0x0E].copy_from_slice(&[0x05, 0x40, 0x32]);
        // 0x0020: MOV TMOD,#0x02; MOV TH0,#0xFC; MOV TL0,#0xFC; MOV IE,#0x82; SETB TR0 (0x8C); SJMP $
        rom[0x20..0x30].copy_from_slice(&[
            0x75, SFR_TMOD, 0x02, 0x75, SFR_TH0, 0xFC, 0x75, SFR_TL0, 0xFC, 0x75, SFR_IE, 0x82,
            0xD2, 0x8C, 0x80, 0xFE,
        ]);

        let mut vm = Tier2It5571Vm::from_rom(rom, It5571BoardConfig::it5571_virtual()).expect("vm");
        vm.step_quantum(40).expect("step");

        assert!(vm.irq_count() >= 2);
        assert!(vm.iram_read(0x40) >= 2);
    }

    #[test]
    fn reserved_opcode_0xa5_fails_closed() {
        let mut vm = Tier2It5571Vm::from_rom(vec![0x00, 0xA5], It5571BoardConfig::it5571_virtual())
            .expect("vm");
        let err = vm.step_quantum(5).expect_err("0xA5 must fail closed");
        assert_eq!(
            err,
            Tier2Error::IllegalOpcode {
                bank: 0,
                pc: 0x0001,
                opcode: 0xA5
            }
        );
    }

    #[test]
    fn timer_mode2_multi_overflow_timer2_remainder_and_irq_priority_work() {
        // Test 1: Timer 0 Mode 2 with TH0 = 0xFF, TL0 = 0xFF across a 4-cycle DIV AB (0x84).
        let rom_t0 = vec![
            0x75, SFR_TMOD, 0x02, // TMOD = Mode 2
            0x75, SFR_TH0, 0xFF, // TH0 = 0xFF (1-cycle period)
            0x75, SFR_TL0, 0xFF, // TL0 = 0xFF
            0x75, SFR_B, 0x02, // B = 2
            0xD2, 0x8C, // SETB TR0 (1 cycle)
            0x84, // DIV AB (4 cycles -> 4 overflows, TL0 stays 0xFF)
            0x80, 0xFE,
        ];
        let mut vm =
            Tier2It5571Vm::from_rom(rom_t0, It5571BoardConfig::it5571_virtual()).expect("vm");
        vm.step_quantum(6).expect("step");
        assert_eq!(vm.sfr_read(SFR_TL0), 0xFF);
        assert_ne!(vm.sfr_read(SFR_TCON) & 0x20, 0);

        // Test 2: Timer 2 16-bit auto-reload preserves post-overflow remainder across 4-cycle DIV AB,
        // and Baud Rate Generator mode (TCLK=0x10) forces auto-reload even when CP/RL2=1.
        let rom_t2 = vec![
            0x75, SFR_RCAP2H, 0xFF, // RCAP2 = 0xFF00
            0x75, SFR_RCAP2L, 0x00, //
            0x75, SFR_TH2, 0xFF, // TH2:TL2 = 0xFFFC
            0x75, SFR_TL2, 0xFC, //
            0x75, SFR_B, 0x02, // B = 2
            0x75, SFR_T2CON, 0x04, // TR2 = 1 (2 cycles -> 0xFFFE, no overflow yet)
            0x84, // DIV AB (4 cycles -> 0xFFFE + 4 overflows with remainder 2 -> 0xFF02)
            0x80, 0xFE,
        ];
        let mut vm2 =
            Tier2It5571Vm::from_rom(rom_t2, It5571BoardConfig::it5571_virtual()).expect("vm2");
        vm2.step_quantum(6).expect("step before DIV AB");
        assert_eq!(vm2.sfr_read(SFR_TH2), 0xFF);
        assert_eq!(vm2.sfr_read(SFR_TL2), 0xFE);
        assert_eq!(vm2.sfr_read(SFR_T2CON) & 0x80, 0);
        vm2.step_quantum(1).expect("step DIV AB");
        assert_eq!(vm2.sfr_read(SFR_TH2), 0xFF);
        assert_eq!(vm2.sfr_read(SFR_TL2), 0x02);
        assert_ne!(vm2.sfr_read(SFR_T2CON) & 0x80, 0);

        let rom_t2_brg = vec![
            0x75, SFR_RCAP2H, 0xFF, // RCAP2 = 0xFF10
            0x75, SFR_RCAP2L, 0x10, //
            0x75, SFR_TH2, 0xFF, // TH2:TL2 = 0xFFFF
            0x75, SFR_TL2, 0xFF, //
            0x75, SFR_T2CON,
            0x15, // TCLK=1, TR2=1, CP/RL2=1 (BRG ignores CP/RL2 -> auto-reload, no TF2)
            0x80, 0xFE,
        ];
        let mut vm2_brg = Tier2It5571Vm::from_rom(rom_t2_brg, It5571BoardConfig::it5571_virtual())
            .expect("vm2_brg");
        vm2_brg.step_quantum(5).expect("step brg");
        assert_eq!(vm2_brg.sfr_read(SFR_TH2), 0xFF);
        assert_eq!(vm2_brg.sfr_read(SFR_TL2), 0x11);
        assert_eq!(
            vm2_brg.sfr_read(SFR_T2CON) & 0x80,
            0,
            "BRG mode must not set TF2"
        );

        // Test 3: High-priority Timer 1 (IP.3 = 1) preempts low-priority Timer 0 ISR BEFORE T0 finishes.
        let mut rom_irq = vec![0x00u8; 0x60];
        rom_irq[0..3].copy_from_slice(&[0x02, 0x00, 0x30]); // LJMP 0x0030
                                                            // 0x000B (T0 low-prio ISR): SETB TF1 (0x8F); NOP; INC 0x40; RETI
        rom_irq[0x0B..0x11].copy_from_slice(&[0xD2, 0x8F, 0x00, 0x05, 0x40, 0x32]);
        // 0x001B (T1 high-prio ISR): MOV 0x43, 0x40; INC 0x41; RETI
        rom_irq[0x1B..0x21].copy_from_slice(&[0x85, 0x40, 0x43, 0x05, 0x41, 0x32]);
        // 0x0030: MOV 0x43,#0xFF; MOV IP,#0x08; MOV IE,#0x8A; SETB TF0 (0x8D); INC 0x42; SJMP $
        rom_irq[0x30..0x3F].copy_from_slice(&[
            0x75, 0x43, 0xFF, 0x75, SFR_IP, 0x08, 0x75, SFR_IE, 0x8A, 0xD2, 0x8D, 0x05, 0x42, 0x80,
            0xFE,
        ]);
        let mut vm3 =
            Tier2It5571Vm::from_rom(rom_irq, It5571BoardConfig::it5571_virtual()).expect("vm3");
        vm3.step_quantum(20).expect("step");
        assert_eq!(vm3.iram_read(0x40), 1, "low-prio T0 ISR must complete");
        assert_eq!(vm3.iram_read(0x41), 1, "high-prio T1 ISR must run");
        assert_eq!(
            vm3.iram_read(0x43),
            0,
            "high-prio T1 ISR must preempt T0 before T0 increments 0x40"
        );
        assert_eq!(vm3.iram_read(0x42), 1, "main loop must advance after RETI");

        // Test 4: RETI guarantees 1 main-loop instruction executes before re-entering latched TF2 (0x002B).
        let mut rom_tf2 = vec![0x00u8; 0x60];
        rom_tf2[0..3].copy_from_slice(&[0x02, 0x00, 0x30]); // LJMP 0x0030
                                                            // 0x002B (T2 ISR, leaves TF2 latched): INC 0x44; RETI
        rom_tf2[0x2B..0x2E].copy_from_slice(&[0x05, 0x44, 0x32]);
        // 0x0030: MOV IE,#0xA0 (EA|ET2); MOV T2CON,#0x80 (TF2=1); INC 0x45; INC 0x45; CLR EA (0xAF); SJMP $
        rom_tf2[0x30..0x3E].copy_from_slice(&[
            0x75, SFR_IE, 0xA0, 0x75, SFR_T2CON, 0x80, 0x05, 0x45, 0x05, 0x45, 0xC2, 0xAF, 0x80,
            0xFE,
        ]);
        let mut vm4 =
            Tier2It5571Vm::from_rom(rom_tf2, It5571BoardConfig::it5571_virtual()).expect("vm4");
        vm4.step_quantum(20).expect("step tf2");
        assert_eq!(
            vm4.iram_read(0x44),
            3,
            "latched TF2 must re-enter after each single main-loop instruction until CLR EA"
        );
        assert_eq!(
            vm4.iram_read(0x45),
            2,
            "RETI 1-instruction inhibit must let main loop execute both INC 0x45 instructions"
        );
    }

    #[test]
    fn ha3_07_differential_tier2_matches_it5571_on_cleanroom_firmware() {
        let asm = include_str!("../../cleanroom-stubs/cleanroom_ec_8051.asm");
        let rom = crate::it5571::assemble_8051(asm).expect("assemble cleanroom EC");
        let mut t1_vm = crate::it5571::It5571Vm::from_rom(rom.clone()).expect("It5571Vm");
        let mut t2_vm =
            Tier2It5571Vm::from_rom(rom, It5571BoardConfig::default()).expect("Tier2It5571Vm");

        t1_vm.xram_mut().write(0x0410, 50).unwrap();
        t2_vm.xdata_write(0x0410, 50);
        t1_vm.xram_mut().write(0x0420, 240).unwrap();
        t2_vm.xdata_write(0x0420, 240);
        t1_vm.xram_mut().write(0x0430, 0x15).unwrap();
        t2_vm.xdata_write(0x0430, 0x15);

        t1_vm.step_quantum(40).expect("t1 step");
        t2_vm.step_quantum(40).expect("t2 step");

        assert_eq!(t1_vm.xram().read(0x0421).unwrap(), t2_vm.xdata_read(0x0421));
        assert_eq!(t1_vm.xram().read(0x0431).unwrap(), t2_vm.xdata_read(0x0431));
        assert_eq!(t1_vm.xram().read(0x0440).unwrap(), t2_vm.xdata_read(0x0440));
        assert_ne!(
            t2_vm.xdata_read(0x0421),
            0,
            "cleanroom fan output must be computed"
        );
    }

    #[test]
    fn ha3_07_smfi_follow_mode_jedec_id_and_cs_deassert_on_read() {
        let mut vm = Tier2It5571Vm::from_rom(
            vec![0x00, 0xDE, 0xAD, 0xBE, 0xEF],
            It5571BoardConfig::default(),
        )
        .unwrap();
        vm.xdata_write(MMIO_ECINDAR3, 0x4F);
        vm.xdata_write(MMIO_ECINDAR2, 0xFF);
        vm.xdata_write(MMIO_ECINDAR1, 0xFD);
        vm.write_xdata_mmio(MMIO_ECINDDR, 0x9F);
        assert_eq!(vm.read_xdata_mmio(MMIO_ECINDDR), 0xC8);
        assert_eq!(vm.read_xdata_mmio(MMIO_ECINDDR), 0x40);
        assert_eq!(vm.read_xdata_mmio(MMIO_ECINDDR), 0x12);
        vm.xdata_write(MMIO_ECINDAR1, 0xFE);
        assert_eq!(vm.read_xdata_mmio(MMIO_ECINDDR), 0xFF);
        assert_eq!(vm.smfi_spi_cmd, 0);
    }

    #[test]
    fn ha3_07_timer1_continues_running_when_timer0_in_mode3() {
        let rom = vec![
            0x75, SFR_TMOD, 0x23, 0x75, SFR_TH1, 0xF0, 0x75, SFR_TL1, 0xF0, 0x00, 0x00, 0x00, 0x00,
        ];
        let mut vm = Tier2It5571Vm::from_rom(rom, It5571BoardConfig::default()).unwrap();
        vm.step_quantum(6).unwrap();
        assert_ne!(vm.sfr_raw(SFR_TL1), 0xF0);
    }

    #[test]
    fn ha3_07_div_by_zero_da_a_and_negative_bounds() {
        let rom = vec![
            0x74, 0x55, 0x75, 0xF0, 0x00, 0x84, 0x74, 0x9A, 0xD4, 0x80, 0xFE,
        ];
        let mut vm = Tier2It5571Vm::from_rom(rom, It5571BoardConfig::default()).unwrap();
        vm.step_quantum(3).unwrap();
        assert_ne!(vm.psw() & 0x04, 0);
        assert_eq!(vm.psw() & 0x80, 0);
        vm.step_quantum(2).unwrap();
        assert_eq!(vm.acc(), 0x00);
        assert_ne!(vm.psw() & 0x80, 0);

        assert!(Tier2It5571Vm::from_rom(Vec::new(), It5571BoardConfig::default()).is_err());
        assert!(
            Tier2It5571Vm::from_rom(vec![0; MAX_ROM_BYTES + 1], It5571BoardConfig::default())
                .is_err()
        );
    }
}
