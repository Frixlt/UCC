// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI command runners.

pub mod charging;
pub mod cooler;
pub mod cpu;
pub mod devices;
pub mod dgpu_tuning;
pub mod diagnostics;
pub mod ec;
pub mod fan;
pub mod gpu;
pub mod hardware;
pub mod hotkeys;
pub mod keyboard;
pub mod lifecycle;
pub mod lightbar;
pub mod migrate;
pub mod monitor;
pub mod mux;
pub mod power;
pub mod power_limits;
pub mod profile;
pub mod statemap;
pub mod status;

type KeepaliveFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + 'a>>;
