// SPDX-License-Identifier: GPL-3.0-or-later
#![forbid(unsafe_code)]
//! `ucc-sim-verify`: Phase 0a-Clock & Phase 1 deterministic verification stack.
//!
//! Zero direct third-party dependencies; strictly avoids `HashMap`/`HashSet` in favor of
//! deterministic `BTreeMap`/`BTreeSet`/`VecDeque`.
//!
//! Modules:
//! - [`prng`]: Deterministic SplitMix64 / Xorshift64* PRNG, property runner (`>= 512` cases),
//!   shrinking/minimization, and regression corpus replay.
//! - [`ec_regs`]: Uniwill EC register validation (`0x07A6`, `0x07B9`, `0x07D0`, `0x07C5`, `0x0743`,
//!   `PWBT`, `PWDB`, `PWUP`).
//! - [`write_state`]: 11-state `WriteState` transaction machine and stateful `10..=50` op runner.
//! - [`fsm_model`]: Exhaustive BFS model checker for `ProfileTx + Lifecycle + Ownership + Deadman`
//!   with `>= 4,000` reachable states, depth `>= 10`, 100% transition coverage, witness reachability,
//!   and mutant-kill verification across all safety invariants.
//! - [`bug_corpus`]: Structured 16-defect v1.0 bug-reintroduction corpus (`BUG-01` .. `BUG-16`).
//! - [`domain_guards`]: Domain 1–4 invariant & guard checks (RamFan, battery, Linux O_CLOEXEC, etc.).

pub mod bug_corpus;
pub mod domain_guards;
pub mod ec_regs;
pub mod fsm_model;
pub mod prng;
pub mod write_state;
