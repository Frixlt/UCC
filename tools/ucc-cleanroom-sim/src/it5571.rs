// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal clean-room 8051/IT5571 interpreter with EC XRAM (`0x0400..=0x0FFF`).
//!
//! Designed for Phase 0b Public CI feasibility verification:
//! - Executes clean-room 8051 test images (`<= 1 KiB`) without vendor ROM dumps.
//! - Supports Multi-Rate Causality (§2.4): bounded instruction quantums return
//!   [`StepOutcome::QuantumExhausted`] together with deterministic
//!   `Vec<TimestampedActuatorEvent>`.
//! - Fails closed on any unknown opcode via [`It5571Error::UnsupportedInstruction`].

use std::collections::BTreeMap;
use std::fmt;

/// Start of the EC XRAM address window modeled by this clean-room VM.
pub const XRAM_START: u16 = 0x0400;
/// End (inclusive) of the EC XRAM address window modeled by this clean-room VM.
pub const XRAM_END: u16 = 0x0FFF;
/// Total size of the modeled EC XRAM window in bytes (`0x0C00` = 3072 bytes).
pub const XRAM_SIZE: usize = (XRAM_END - XRAM_START + 1) as usize;
/// Maximum allowed assembled size of a clean-room 8051 image (`1 KiB`).
pub const MAX_CLEANROOM_IMAGE_BYTES: usize = 1024;
/// Default deterministic machine cycle duration in nanoseconds (8 MHz -> 125 ns/cycle).
pub const DEFAULT_NS_PER_CYCLE: u64 = 125;

/// Clean-room XRAM register: simulated temperature sensor input (deg C).
pub const XRAM_REG_TEMP_C: u16 = 0x0410;
/// Clean-room XRAM register: host-requested fan duty raw value.
pub const XRAM_REG_FAN_TARGET_DUTY: u16 = 0x0420;
/// Clean-room XRAM register: EC-applied fan duty raw value (actuator output).
pub const XRAM_REG_FAN_APPLIED_DUTY: u16 = 0x0421;
/// Clean-room XRAM register: host-requested PWUP level.
pub const XRAM_REG_PWUP_REQUEST: u16 = 0x0430;
/// Clean-room XRAM register: EC-applied PWUP level (actuator output).
pub const XRAM_REG_PWUP_APPLIED: u16 = 0x0431;
/// Clean-room XRAM register: latched WMI event code.
pub const XRAM_REG_WMI_EVENT_CODE: u16 = 0x0432;
/// Clean-room XRAM register: EC main-loop heartbeat counter.
pub const XRAM_REG_LOOP_COUNTER: u16 = 0x0440;

const PSW_CY_MASK: u8 = 0x80;

/// Observable actuator state change emitted by EC XRAM writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActuatorChange {
    /// Applied fan PWM duty changed on the given channel (`0..=200` raw).
    FanDuty { channel: u8, raw_duty: u8 },
    /// Applied power-up (PWUP) boost level changed (`0..=7`).
    PowerLevel { level: u8 },
    /// WMI event code latched by EC.
    WmiEventLatch { code: u8 },
    /// Generic XRAM register mutation within `0x0400..=0x0FFF`.
    XramWrite {
        addr: u16,
        old_value: u8,
        new_value: u8,
    },
}

/// Actuator change stamped with the deterministic `BootClock` timestamp (`boot_ns`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimestampedActuatorEvent {
    pub boot_ns: u64,
    pub change: ActuatorChange,
}

/// Outcome of stepping the clean-room IT5571 VM for a bounded instruction quantum.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepOutcome {
    /// The requested instruction quantum was consumed cleanly.
    QuantumExhausted {
        executed_instructions: u64,
        executed_cycles: u64,
        boot_ns: u64,
    },
    /// Execution halted cleanly (reserved for explicit halt states).
    Halted { pc: u16, boot_ns: u64 },
}

/// Combined result of a single multi-rate VM step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepReport {
    pub outcome: StepOutcome,
    pub events: Vec<TimestampedActuatorEvent>,
}

/// Fail-closed error type for the clean-room 8051/IT5571 VM and assembler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum It5571Error {
    /// Encountered an unimplemented or illegal 8051 opcode (fail-closed).
    UnsupportedInstruction { opcode: u8, pc: u16 },
    /// Program counter moved outside the loaded ROM image.
    ProgramCounterOutOfBounds { pc: u16, rom_len: usize },
    /// Attempted XRAM access outside `0x0400..=0x0FFF`.
    XramOutOfBounds { addr: u16 },
    /// Clean-room ROM image exceeds the 1 KiB limit.
    ImageTooLarge { size: usize, max_size: usize },
    /// Syntax or encoding error while assembling clean-room 8051 source.
    AssemblyError { line: usize, message: String },
}

impl fmt::Display for It5571Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedInstruction { opcode, pc } => {
                write!(
                    f,
                    "unsupported 8051 instruction opcode 0x{opcode:02X} at PC=0x{pc:04X}"
                )
            }
            Self::ProgramCounterOutOfBounds { pc, rom_len } => {
                write!(
                    f,
                    "program counter 0x{pc:04X} out of bounds for ROM length {rom_len}"
                )
            }
            Self::XramOutOfBounds { addr } => {
                write!(
                    f,
                    "XRAM address 0x{addr:04X} outside valid window 0x{XRAM_START:04X}..=0x{XRAM_END:04X}"
                )
            }
            Self::ImageTooLarge { size, max_size } => {
                write!(
                    f,
                    "clean-room 8051 image size {size} bytes exceeds max {max_size} bytes"
                )
            }
            Self::AssemblyError { line, message } => {
                write!(f, "8051 assembly error at line {line}: {message}")
            }
        }
    }
}

impl std::error::Error for It5571Error {}

/// Bounded EC XRAM memory window covering `0x0400..=0x0FFF`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Xram {
    bytes: [u8; XRAM_SIZE],
}

impl Default for Xram {
    fn default() -> Self {
        Self::new()
    }
}

impl Xram {
    /// Creates a zero-initialized XRAM window (`0x0400..=0x0FFF`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            bytes: [0u8; XRAM_SIZE],
        }
    }

    fn offset(addr: u16) -> Result<usize, It5571Error> {
        if !(XRAM_START..=XRAM_END).contains(&addr) {
            return Err(It5571Error::XramOutOfBounds { addr });
        }
        Ok((addr - XRAM_START) as usize)
    }

    /// Reads one byte from XRAM within `0x0400..=0x0FFF`.
    pub fn read(&self, addr: u16) -> Result<u8, It5571Error> {
        let idx = Self::offset(addr)?;
        Ok(self.bytes[idx])
    }

    /// Writes one byte to XRAM within `0x0400..=0x0FFF`, returning the previous value.
    pub fn write(&mut self, addr: u16, value: u8) -> Result<u8, It5571Error> {
        let idx = Self::offset(addr)?;
        let prev = self.bytes[idx];
        self.bytes[idx] = value;
        Ok(prev)
    }

    /// Returns a deterministic sparse snapshot of all non-zero XRAM bytes.
    #[must_use]
    pub fn non_zero_snapshot(&self) -> BTreeMap<u16, u8> {
        let mut map = BTreeMap::new();
        for (addr, &val) in (XRAM_START..=XRAM_END).zip(self.bytes.iter()) {
            if val != 0 {
                map.insert(addr, val);
            }
        }
        map
    }
}

/// Minimal clean-room 8051/IT5571 virtual machine.
#[derive(Debug, Clone)]
pub struct It5571Vm {
    rom: Vec<u8>,
    iram: [u8; 256],
    xram: Xram,
    pc: u16,
    acc: u8,
    dptr: u16,
    psw: u8,
    boot_ns: u64,
    ns_per_cycle: u64,
    total_instructions: u64,
    total_cycles: u64,
}

impl It5571Vm {
    /// Constructs a VM from raw 8051 ROM bytes (enforcing `<= 1 KiB`).
    pub fn from_rom(rom: Vec<u8>) -> Result<Self, It5571Error> {
        if rom.is_empty() {
            return Err(It5571Error::ProgramCounterOutOfBounds { pc: 0, rom_len: 0 });
        }
        if rom.len() > MAX_CLEANROOM_IMAGE_BYTES {
            return Err(It5571Error::ImageTooLarge {
                size: rom.len(),
                max_size: MAX_CLEANROOM_IMAGE_BYTES,
            });
        }
        Ok(Self {
            rom,
            iram: [0u8; 256],
            xram: Xram::new(),
            pc: 0,
            acc: 0,
            dptr: 0,
            psw: 0,
            boot_ns: 0,
            ns_per_cycle: DEFAULT_NS_PER_CYCLE,
            total_instructions: 0,
            total_cycles: 0,
        })
    }

    /// Assembles clean-room 8051 assembly source and constructs a VM.
    pub fn from_asm(source: &str) -> Result<Self, It5571Error> {
        let rom = assemble_8051(source)?;
        Self::from_rom(rom)
    }

    /// Returns a shared reference to the EC XRAM window.
    #[must_use]
    pub fn xram(&self) -> &Xram {
        &self.xram
    }

    /// Returns a mutable reference to the EC XRAM window.
    pub fn xram_mut(&mut self) -> &mut Xram {
        &mut self.xram
    }

    /// Returns the current program counter.
    #[must_use]
    pub fn pc(&self) -> u16 {
        self.pc
    }

    /// Returns the current accumulator (`A`) register value.
    #[must_use]
    pub fn acc(&self) -> u8 {
        self.acc
    }

    /// Returns the current `DPTR` register value.
    #[must_use]
    pub fn dptr(&self) -> u16 {
        self.dptr
    }

    /// Returns the current deterministic `BootClock` timestamp in nanoseconds.
    #[must_use]
    pub fn boot_ns(&self) -> u64 {
        self.boot_ns
    }

    /// Returns total instructions executed since reset.
    #[must_use]
    pub fn total_instructions(&self) -> u64 {
        self.total_instructions
    }

    /// Returns total machine cycles executed since reset.
    #[must_use]
    pub fn total_cycles(&self) -> u64 {
        self.total_cycles
    }

    /// Executes up to `max_instructions` instructions and returns a [`StepReport`].
    ///
    /// Fails closed on any unsupported opcode or out-of-bounds ROM/XRAM access.
    pub fn step_quantum(&mut self, max_instructions: u64) -> Result<StepReport, It5571Error> {
        let mut events = Vec::new();
        let outcome = self.step_quantum_into(max_instructions, &mut events)?;
        Ok(StepReport { outcome, events })
    }

    /// Executes up to `max_instructions` instructions, appending emitted actuator events
    /// into caller-owned `events` to allow buffer reuse across quantums.
    ///
    /// Fails closed on any unsupported opcode or out-of-bounds ROM/XRAM access.
    pub fn step_quantum_into(
        &mut self,
        max_instructions: u64,
        events: &mut Vec<TimestampedActuatorEvent>,
    ) -> Result<StepOutcome, It5571Error> {
        let mut executed_instructions = 0u64;
        let mut executed_cycles = 0u64;
        let mut boot_ns = self.boot_ns;
        let ns_per_cycle = self.ns_per_cycle;

        while executed_instructions < max_instructions {
            let (cycles, event) = match self.step_one() {
                Ok(step) => step,
                Err(err) => {
                    self.total_instructions = self
                        .total_instructions
                        .saturating_add(executed_instructions);
                    self.total_cycles = self.total_cycles.saturating_add(executed_cycles);
                    self.boot_ns = boot_ns;
                    return Err(err);
                }
            };
            executed_instructions += 1;
            executed_cycles = executed_cycles.saturating_add(cycles);
            boot_ns = boot_ns.saturating_add(cycles.saturating_mul(ns_per_cycle));
            if let Some(change) = event {
                events.push(TimestampedActuatorEvent { boot_ns, change });
            }
        }

        self.total_instructions = self
            .total_instructions
            .saturating_add(executed_instructions);
        self.total_cycles = self.total_cycles.saturating_add(executed_cycles);
        self.boot_ns = boot_ns;

        Ok(StepOutcome::QuantumExhausted {
            executed_instructions,
            executed_cycles,
            boot_ns,
        })
    }

    #[inline]
    fn fetch_u8(&self, addr: u16) -> Result<u8, It5571Error> {
        self.rom
            .get(usize::from(addr))
            .copied()
            .ok_or(It5571Error::ProgramCounterOutOfBounds {
                pc: addr,
                rom_len: self.rom.len(),
            })
    }

    fn set_carry(&mut self, carry: bool) {
        if carry {
            self.psw |= PSW_CY_MASK;
        } else {
            self.psw &= !PSW_CY_MASK;
        }
    }

    fn carry(&self) -> bool {
        (self.psw & PSW_CY_MASK) != 0
    }

    fn apply_rel(next_pc: u16, rel: u8) -> u16 {
        next_pc.wrapping_add_signed(i16::from(rel.cast_signed()))
    }

    #[inline]
    fn step_one(&mut self) -> Result<(u64, Option<ActuatorChange>), It5571Error> {
        let pc = self.pc;
        let opcode = self.fetch_u8(pc)?;

        match opcode {
            // NOP
            0x00 => {
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // LJMP addr16
            0x02 => {
                let hi = self.fetch_u8(pc.wrapping_add(1))?;
                let lo = self.fetch_u8(pc.wrapping_add(2))?;
                self.pc = u16::from_be_bytes([hi, lo]);
                Ok((2, None))
            }
            // INC A
            0x04 => {
                self.acc = self.acc.wrapping_add(1);
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // DEC A
            0x14 => {
                self.acc = self.acc.wrapping_sub(1);
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // ADD A, #imm8
            0x24 => {
                let imm = self.fetch_u8(pc.wrapping_add(1))?;
                let (sum, carry) = self.acc.overflowing_add(imm);
                self.acc = sum;
                self.set_carry(carry);
                self.pc = pc.wrapping_add(2);
                Ok((1, None))
            }
            // ADD A, Rn
            0x28..=0x2F => {
                let reg = usize::from(opcode - 0x28);
                let (sum, carry) = self.acc.overflowing_add(self.iram[reg]);
                self.acc = sum;
                self.set_carry(carry);
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // JC rel8
            0x40 => {
                let rel = self.fetch_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if self.carry() {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok((2, None))
            }
            // ORL A, #imm8
            0x44 => {
                let imm = self.fetch_u8(pc.wrapping_add(1))?;
                self.acc |= imm;
                self.pc = pc.wrapping_add(2);
                Ok((1, None))
            }
            // JNC rel8
            0x50 => {
                let rel = self.fetch_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if !self.carry() {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok((2, None))
            }
            // ANL A, #imm8
            0x54 => {
                let imm = self.fetch_u8(pc.wrapping_add(1))?;
                self.acc &= imm;
                self.pc = pc.wrapping_add(2);
                Ok((1, None))
            }
            // JZ rel8
            0x60 => {
                let rel = self.fetch_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if self.acc == 0 {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok((2, None))
            }
            // JNZ rel8
            0x70 => {
                let rel = self.fetch_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = if self.acc != 0 {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok((2, None))
            }
            // MOV A, #imm8
            0x74 => {
                let imm = self.fetch_u8(pc.wrapping_add(1))?;
                self.acc = imm;
                self.pc = pc.wrapping_add(2);
                Ok((1, None))
            }
            // MOV Rn, #imm8
            0x78..=0x7F => {
                let reg = usize::from(opcode - 0x78);
                let imm = self.fetch_u8(pc.wrapping_add(1))?;
                self.iram[reg] = imm;
                self.pc = pc.wrapping_add(2);
                Ok((1, None))
            }
            // SJMP rel8
            0x80 => {
                let rel = self.fetch_u8(pc.wrapping_add(1))?;
                let next = pc.wrapping_add(2);
                self.pc = Self::apply_rel(next, rel);
                Ok((2, None))
            }
            // MOV DPTR, #imm16
            0x90 => {
                let hi = self.fetch_u8(pc.wrapping_add(1))?;
                let lo = self.fetch_u8(pc.wrapping_add(2))?;
                self.dptr = u16::from_be_bytes([hi, lo]);
                self.pc = pc.wrapping_add(3);
                Ok((2, None))
            }
            // INC DPTR
            0xA3 => {
                self.dptr = self.dptr.wrapping_add(1);
                self.pc = pc.wrapping_add(1);
                Ok((2, None))
            }
            // CJNE A, #imm8, rel8
            0xB4 => {
                let imm = self.fetch_u8(pc.wrapping_add(1))?;
                let rel = self.fetch_u8(pc.wrapping_add(2))?;
                let next = pc.wrapping_add(3);
                self.set_carry(self.acc < imm);
                self.pc = if self.acc != imm {
                    Self::apply_rel(next, rel)
                } else {
                    next
                };
                Ok((2, None))
            }
            // MOVX A, @DPTR
            0xE0 => {
                let val = self.xram.read(self.dptr)?;
                self.acc = val;
                self.pc = pc.wrapping_add(1);
                Ok((2, None))
            }
            // CLR A
            0xE4 => {
                self.acc = 0;
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // MOV A, Rn
            0xE8..=0xEF => {
                let reg = usize::from(opcode - 0xE8);
                self.acc = self.iram[reg];
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // MOVX @DPTR, A
            0xF0 => {
                let addr = self.dptr;
                let new_val = self.acc;
                let old_val = self.xram.write(addr, new_val)?;
                self.pc = pc.wrapping_add(1);
                let change = classify_actuator_write(addr, old_val, new_val);
                Ok((2, Some(change)))
            }
            // MOV Rn, A
            0xF8..=0xFF => {
                let reg = usize::from(opcode - 0xF8);
                self.iram[reg] = self.acc;
                self.pc = pc.wrapping_add(1);
                Ok((1, None))
            }
            // Fail-closed on any unknown or unmodeled opcode
            _ => Err(It5571Error::UnsupportedInstruction { opcode, pc }),
        }
    }
}

fn classify_actuator_write(addr: u16, old_value: u8, new_value: u8) -> ActuatorChange {
    match addr {
        XRAM_REG_FAN_APPLIED_DUTY => ActuatorChange::FanDuty {
            channel: 0,
            raw_duty: new_value,
        },
        XRAM_REG_PWUP_APPLIED => ActuatorChange::PowerLevel { level: new_value },
        XRAM_REG_WMI_EVENT_CODE => ActuatorChange::WmiEventLatch { code: new_value },
        _ => ActuatorChange::XramWrite {
            addr,
            old_value,
            new_value,
        },
    }
}

/// Two-pass clean-room 8051 assembler for Phase 0b test stubs.
pub fn assemble_8051(source: &str) -> Result<Vec<u8>, It5571Error> {
    #[derive(Debug)]
    struct ParsedLine {
        line_no: usize,
        addr: u16,
        mnemonic: String,
        operands: Vec<String>,
    }

    let mut labels: BTreeMap<String, u16> = BTreeMap::new();
    let mut parsed: Vec<ParsedLine> = Vec::new();
    let mut pc: u16 = 0;

    // Pass 1: collect labels and instruction addresses.
    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let code = raw_line.split(';').next().unwrap_or("").trim();
        if code.is_empty() {
            continue;
        }

        let rest = if let Some((label, after)) = code.split_once(':') {
            let label = label.trim().to_ascii_uppercase();
            if label.is_empty() {
                return Err(It5571Error::AssemblyError {
                    line: line_no,
                    message: "empty label".to_string(),
                });
            }
            if labels.insert(label.clone(), pc).is_some() {
                return Err(It5571Error::AssemblyError {
                    line: line_no,
                    message: format!("duplicate label '{label}'"),
                });
            }
            after.trim()
        } else {
            code
        };

        if rest.is_empty() {
            continue;
        }

        let mut parts = rest.splitn(2, char::is_whitespace);
        let mnemonic = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        let operands: Vec<String> = if let Some(rest) = parts.next() {
            let mut ops = Vec::new();
            for raw_op in rest.split(',') {
                let op = raw_op.trim().to_ascii_uppercase();
                if op.is_empty() {
                    return Err(It5571Error::AssemblyError {
                        line: line_no,
                        message: "empty operand in comma-separated list".to_string(),
                    });
                }
                ops.push(op);
            }
            ops
        } else {
            Vec::new()
        };

        if mnemonic == "ORG" {
            if operands.len() != 1 {
                return Err(It5571Error::AssemblyError {
                    line: line_no,
                    message: "ORG requires exactly one address operand".to_string(),
                });
            }
            let new_pc = parse_u16(&operands[0], line_no)?;
            if new_pc < pc {
                return Err(It5571Error::AssemblyError {
                    line: line_no,
                    message: format!(
                        "backward ORG 0x{new_pc:04X} < current PC 0x{pc:04X} is forbidden"
                    ),
                });
            }
            if usize::from(new_pc) > MAX_CLEANROOM_IMAGE_BYTES {
                return Err(It5571Error::ImageTooLarge {
                    size: usize::from(new_pc),
                    max_size: MAX_CLEANROOM_IMAGE_BYTES,
                });
            }
            pc = new_pc;
            continue;
        }

        let size = instruction_size(&mnemonic, &operands, line_no)?;
        parsed.push(ParsedLine {
            line_no,
            addr: pc,
            mnemonic,
            operands,
        });
        pc = pc
            .checked_add(size)
            .ok_or_else(|| It5571Error::AssemblyError {
                line: line_no,
                message: "program address overflow".to_string(),
            })?;
        if usize::from(pc) > MAX_CLEANROOM_IMAGE_BYTES {
            return Err(It5571Error::ImageTooLarge {
                size: usize::from(pc),
                max_size: MAX_CLEANROOM_IMAGE_BYTES,
            });
        }
    }

    // Pass 2: emit bytes.
    let mut rom = Vec::with_capacity(usize::from(pc));
    for item in &parsed {
        let target_len = usize::from(item.addr);
        if rom.len() < target_len {
            rom.resize(target_len, 0x00);
        } else if rom.len() > target_len {
            return Err(It5571Error::AssemblyError {
                line: item.line_no,
                message: format!(
                    "overlapping ROM emission at 0x{:04X} (rom.len()={})",
                    item.addr,
                    rom.len()
                ),
            });
        }
        encode_instruction(
            &item.mnemonic,
            &item.operands,
            item.addr,
            &labels,
            item.line_no,
            &mut rom,
        )?;
    }

    if rom.len() > MAX_CLEANROOM_IMAGE_BYTES {
        return Err(It5571Error::ImageTooLarge {
            size: rom.len(),
            max_size: MAX_CLEANROOM_IMAGE_BYTES,
        });
    }
    Ok(rom)
}

fn instruction_size(mnemonic: &str, operands: &[String], line: usize) -> Result<u16, It5571Error> {
    match mnemonic {
        "NOP" if operands.is_empty() => Ok(1),
        "LJMP" if operands.len() == 1 => Ok(3),
        "SJMP" | "JZ" | "JNZ" | "JC" | "JNC" if operands.len() == 1 => Ok(2),
        "CLR" | "DEC" | "INC" if operands.len() == 1 => Ok(1),
        "NOP" | "LJMP" | "SJMP" | "JZ" | "JNZ" | "JC" | "JNC" | "CLR" | "DEC" | "INC" => {
            Err(It5571Error::AssemblyError {
                line,
                message: format!("invalid operand count for {mnemonic}: {operands:?}"),
            })
        }
        "ANL" | "ORL" => Ok(2),
        "CJNE" => Ok(3),
        "MOVX" => Ok(1),
        "ADD" => match operands {
            [a, b] if a == "A" && b.starts_with('#') => Ok(2),
            [a, b] if a == "A" && parse_reg(b).is_some() => Ok(1),
            _ => Err(It5571Error::AssemblyError {
                line,
                message: format!("unsupported ADD operands: {operands:?}"),
            }),
        },
        "MOV" => match operands {
            [a, b] if a == "DPTR" && b.starts_with('#') => Ok(3),
            [a, b] if a == "A" && b.starts_with('#') => Ok(2),
            [a, b] if parse_reg(a).is_some() && b.starts_with('#') => Ok(2),
            [a, b] if a == "A" && parse_reg(b).is_some() => Ok(1),
            [a, b] if parse_reg(a).is_some() && b == "A" => Ok(1),
            _ => Err(It5571Error::AssemblyError {
                line,
                message: format!("unsupported MOV operands: {operands:?}"),
            }),
        },
        _ => Err(It5571Error::AssemblyError {
            line,
            message: format!("unsupported mnemonic '{mnemonic}'"),
        }),
    }
}

fn encode_instruction(
    mnemonic: &str,
    operands: &[String],
    addr: u16,
    labels: &BTreeMap<String, u16>,
    line: usize,
    out: &mut Vec<u8>,
) -> Result<(), It5571Error> {
    match mnemonic {
        "NOP" => out.push(0x00),
        "LJMP" => {
            let target = resolve_addr(operands.first(), labels, line)?;
            let [hi, lo] = target.to_be_bytes();
            out.extend_from_slice(&[0x02, hi, lo]);
        }
        "INC" => match operands.first().map(String::as_str) {
            Some("A") => out.push(0x04),
            Some("DPTR") => out.push(0xA3),
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported INC operands: {operands:?}"),
                });
            }
        },
        "DEC" => match operands.first().map(String::as_str) {
            Some("A") => out.push(0x14),
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported DEC operands: {operands:?}"),
                });
            }
        },
        "CLR" => match operands.first().map(String::as_str) {
            Some("A") => out.push(0xE4),
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported CLR operands: {operands:?}"),
                });
            }
        },
        "ADD" => match operands {
            [a, b] if a == "A" && b.starts_with('#') => {
                let imm = parse_imm8(b, line)?;
                out.extend_from_slice(&[0x24, imm]);
            }
            [a, b] if a == "A" => {
                let r = parse_reg(b).ok_or_else(|| It5571Error::AssemblyError {
                    line,
                    message: format!("invalid register '{b}'"),
                })?;
                out.push(0x28 + r);
            }
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported ADD operands: {operands:?}"),
                });
            }
        },
        "ORL" => match operands {
            [a, b] if a == "A" && b.starts_with('#') => {
                let imm = parse_imm8(b, line)?;
                out.extend_from_slice(&[0x44, imm]);
            }
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported ORL operands: {operands:?}"),
                });
            }
        },
        "ANL" => match operands {
            [a, b] if a == "A" && b.starts_with('#') => {
                let imm = parse_imm8(b, line)?;
                out.extend_from_slice(&[0x54, imm]);
            }
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported ANL operands: {operands:?}"),
                });
            }
        },
        "JC" => {
            let rel = encode_rel8(operands.first(), addr, 2, labels, line)?;
            out.extend_from_slice(&[0x40, rel]);
        }
        "JNC" => {
            let rel = encode_rel8(operands.first(), addr, 2, labels, line)?;
            out.extend_from_slice(&[0x50, rel]);
        }
        "JZ" => {
            let rel = encode_rel8(operands.first(), addr, 2, labels, line)?;
            out.extend_from_slice(&[0x60, rel]);
        }
        "JNZ" => {
            let rel = encode_rel8(operands.first(), addr, 2, labels, line)?;
            out.extend_from_slice(&[0x70, rel]);
        }
        "SJMP" => {
            let rel = encode_rel8(operands.first(), addr, 2, labels, line)?;
            out.extend_from_slice(&[0x80, rel]);
        }
        "CJNE" => match operands {
            [a, b, target] if a == "A" && b.starts_with('#') => {
                let imm = parse_imm8(b, line)?;
                let rel = encode_rel8(Some(target), addr, 3, labels, line)?;
                out.extend_from_slice(&[0xB4, imm, rel]);
            }
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported CJNE operands: {operands:?}"),
                });
            }
        },
        "MOVX" => match operands {
            [a, b] if a == "A" && b == "@DPTR" => out.push(0xE0),
            [a, b] if a == "@DPTR" && b == "A" => out.push(0xF0),
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported MOVX operands: {operands:?}"),
                });
            }
        },
        "MOV" => match operands {
            [a, b] if a == "DPTR" && b.starts_with('#') => {
                let val = parse_imm16(b, line)?;
                let [hi, lo] = val.to_be_bytes();
                out.extend_from_slice(&[0x90, hi, lo]);
            }
            [a, b] if a == "A" && b.starts_with('#') => {
                let imm = parse_imm8(b, line)?;
                out.extend_from_slice(&[0x74, imm]);
            }
            [a, b] if parse_reg(a).is_some() && b.starts_with('#') => {
                let r = parse_reg(a).unwrap_or(0);
                let imm = parse_imm8(b, line)?;
                out.extend_from_slice(&[0x78 + r, imm]);
            }
            [a, b] if a == "A" && parse_reg(b).is_some() => {
                let r = parse_reg(b).unwrap_or(0);
                out.push(0xE8 + r);
            }
            [a, b] if parse_reg(a).is_some() && b == "A" => {
                let r = parse_reg(a).unwrap_or(0);
                out.push(0xF8 + r);
            }
            _ => {
                return Err(It5571Error::AssemblyError {
                    line,
                    message: format!("unsupported MOV operands: {operands:?}"),
                });
            }
        },
        _ => {
            return Err(It5571Error::AssemblyError {
                line,
                message: format!("unsupported mnemonic '{mnemonic}'"),
            });
        }
    }
    Ok(())
}

fn parse_reg(token: &str) -> Option<u8> {
    let suffix = token.strip_prefix('R')?;
    if suffix.len() == 1 {
        let digit = suffix.as_bytes()[0];
        if (b'0'..=b'7').contains(&digit) {
            return Some(digit - b'0');
        }
    }
    None
}

fn parse_u16(token: &str, line: usize) -> Result<u16, It5571Error> {
    let trimmed = token.trim();
    let parsed = if let Some(hex) = trimmed
        .strip_prefix("0X")
        .or_else(|| trimmed.strip_prefix("0x"))
    {
        u16::from_str_radix(hex, 16)
    } else if let Some(hex) = trimmed.strip_suffix('H') {
        u16::from_str_radix(hex, 16)
    } else {
        trimmed.parse::<u16>()
    };
    parsed.map_err(|_| It5571Error::AssemblyError {
        line,
        message: format!("invalid u16 literal '{token}'"),
    })
}

fn parse_imm8(token: &str, line: usize) -> Result<u8, It5571Error> {
    let stripped = token
        .strip_prefix('#')
        .ok_or_else(|| It5571Error::AssemblyError {
            line,
            message: format!("expected immediate operand, got '{token}'"),
        })?;
    let val = parse_u16(stripped, line)?;
    u8::try_from(val).map_err(|_| It5571Error::AssemblyError {
        line,
        message: format!("immediate value {val} out of u8 range"),
    })
}

fn parse_imm16(token: &str, line: usize) -> Result<u16, It5571Error> {
    let stripped = token
        .strip_prefix('#')
        .ok_or_else(|| It5571Error::AssemblyError {
            line,
            message: format!("expected immediate operand, got '{token}'"),
        })?;
    parse_u16(stripped, line)
}

fn resolve_addr(
    operand: Option<&String>,
    labels: &BTreeMap<String, u16>,
    line: usize,
) -> Result<u16, It5571Error> {
    let op = operand.ok_or_else(|| It5571Error::AssemblyError {
        line,
        message: "missing target operand".to_string(),
    })?;
    if let Some(&addr) = labels.get(op) {
        return Ok(addr);
    }
    parse_u16(op, line)
}

fn encode_rel8(
    operand: Option<&String>,
    instr_addr: u16,
    instr_len: u16,
    labels: &BTreeMap<String, u16>,
    line: usize,
) -> Result<u8, It5571Error> {
    let target = resolve_addr(operand, labels, line)?;
    let next_pc = i32::from(instr_addr) + i32::from(instr_len);
    let delta = i32::from(target) - next_pc;
    let rel = i8::try_from(delta).map_err(|_| It5571Error::AssemblyError {
        line,
        message: format!("relative jump offset {delta} out of i8 range"),
    })?;
    Ok(rel.cast_unsigned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEANROOM_EC_ASM: &str = include_str!("../../cleanroom-stubs/cleanroom_ec_8051.asm");

    #[test]
    fn cleanroom_stub_meets_size_and_line_budget() {
        let line_count = CLEANROOM_EC_ASM.lines().count();
        assert!(
            (60..=120).contains(&line_count),
            "expected 60..=120 lines, got {line_count}"
        );
        assert!(
            CLEANROOM_EC_ASM.len() <= MAX_CLEANROOM_IMAGE_BYTES,
            "expected <= 1024 bytes source, got {}",
            CLEANROOM_EC_ASM.len()
        );
        let rom = assemble_8051(CLEANROOM_EC_ASM).expect("clean-room asm should assemble");
        assert!(!rom.is_empty());
        assert!(rom.len() <= MAX_CLEANROOM_IMAGE_BYTES);
    }

    #[test]
    fn cleanroom_loop_executes_quantum_and_emits_timestamped_events() {
        let mut vm = It5571Vm::from_asm(CLEANROOM_EC_ASM).expect("assemble");
        // Seed host inputs in EC XRAM: temp=50 C, fan_req=240 (>200 clamp), pwup_req=0x15 (masked to 5).
        vm.xram_mut()
            .write(XRAM_REG_TEMP_C, 50)
            .expect("write temp");
        vm.xram_mut()
            .write(XRAM_REG_FAN_TARGET_DUTY, 240)
            .expect("write fan target");
        vm.xram_mut()
            .write(XRAM_REG_PWUP_REQUEST, 0x15)
            .expect("write pwup req");

        let report = vm.step_quantum(64).expect("step quantum");
        assert!(matches!(
            report.outcome,
            StepOutcome::QuantumExhausted {
                executed_instructions: 64,
                ..
            }
        ));
        assert!(!report.events.is_empty());

        // Verify strictly increasing boot_ns timestamps across actuator events.
        for pair in report.events.windows(2) {
            assert!(pair[0].boot_ns < pair[1].boot_ns);
        }

        // Verify clamped fan duty (200 == 0xC8), masked PWUP (5), and non-zero loop counter.
        assert_eq!(
            vm.xram().read(XRAM_REG_FAN_APPLIED_DUTY).expect("read"),
            200
        );
        assert_eq!(vm.xram().read(XRAM_REG_PWUP_APPLIED).expect("read"), 5);
        assert!(vm.xram().read(XRAM_REG_LOOP_COUNTER).expect("read") >= 1);

        assert!(report.events.iter().any(|e| e.change
            == ActuatorChange::FanDuty {
                channel: 0,
                raw_duty: 200
            }));
        assert!(report
            .events
            .iter()
            .any(|e| e.change == ActuatorChange::PowerLevel { level: 5 }));
    }

    #[test]
    fn thermal_override_forces_max_fan_duty_at_85c() {
        let mut vm = It5571Vm::from_asm(CLEANROOM_EC_ASM).expect("assemble");
        vm.xram_mut()
            .write(XRAM_REG_TEMP_C, 85)
            .expect("write temp");
        vm.xram_mut()
            .write(XRAM_REG_FAN_TARGET_DUTY, 60)
            .expect("write fan target");

        let _ = vm.step_quantum(48).expect("step");
        assert_eq!(
            vm.xram().read(XRAM_REG_FAN_APPLIED_DUTY).expect("read"),
            200
        );
    }

    #[test]
    fn unsupported_instruction_fails_closed() {
        // 0x00 (NOP), followed by 0xA5 (reserved/illegal 8051 opcode)
        let mut vm = It5571Vm::from_rom(vec![0x00, 0xA5, 0x00]).expect("rom");
        let err = vm
            .step_quantum(4)
            .expect_err("unknown opcode must fail closed");
        assert_eq!(
            err,
            It5571Error::UnsupportedInstruction {
                opcode: 0xA5,
                pc: 0x0001
            }
        );
        // PC remains pinned at the faulting instruction and XRAM stays untouched.
        assert_eq!(vm.pc(), 0x0001);
        assert!(vm.xram().non_zero_snapshot().is_empty());
    }

    #[test]
    fn xram_out_of_bounds_fails_closed() {
        let mut xram = Xram::new();
        assert_eq!(
            xram.read(0x03FF),
            Err(It5571Error::XramOutOfBounds { addr: 0x03FF })
        );
        assert_eq!(
            xram.write(0x1000, 0x42),
            Err(It5571Error::XramOutOfBounds { addr: 0x1000 })
        );
    }

    #[test]
    fn backward_org_is_rejected() {
        let asm = "ORG 0x0010
NOP
ORG 0x0008
NOP
";
        let res = assemble_8051(asm);
        assert!(matches!(res, Err(It5571Error::AssemblyError { .. })));
    }
}
