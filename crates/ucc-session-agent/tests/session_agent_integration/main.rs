// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

//! End-to-end integration tests for `ucc-session-agent` binary covering
//! `org.freedesktop.Notifications` alerts (`FULL-27-05`), `RefreshAdvisor`
//! interactive action dispatch, and `LidDisplayHandler` DPMS control (`FULL-27-06`).

mod harness;
mod tests;
