// SPDX-License-Identifier: GPL-3.0-or-later
//! Monitor command implementation.

use crate::cli::MonitorArgs;
use crate::client::CliClient;
use crate::format::err_json;
use crate::outln;
use serde_json::json;
use std::fmt;
use std::io::{Cursor, Write};
use std::time::Duration;

struct OptI32(Option<i32>);

impl fmt::Display for OptI32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(n) => n.fmt(f),
            None => f.pad("N/A"),
        }
    }
}

struct OptF64(Option<f64>);

impl fmt::Display for OptF64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(n) => {
                let mut buf = [0u8; 32];
                let mut cursor = Cursor::new(&mut buf[..]);
                if write!(cursor, "{n:.1}").is_ok() {
                    let len = cursor.position() as usize;
                    if let Ok(s) = std::str::from_utf8(&buf[..len]) {
                        return f.pad(s);
                    }
                }
                write!(f, "{n:.1}")
            }
            None => f.pad("N/A"),
        }
    }
}

pub async fn run_monitor(
    client: &CliClient,
    args: &MonitorArgs,
    json_mode: bool,
) -> Result<(), i32> {
    if args.count < 0 {
        return Err(err_json(
            "--count must be >= 0 (0 = continuous)",
            json_mode,
            1,
        ));
    }
    if args.interval < 1 {
        return Err(err_json("--interval must be >= 1", json_mode, 1));
    }
    let mut remaining = args.count;
    let interval = Duration::from_secs(args.interval);
    let mut first = true;

    while args.count <= 0 || remaining > 0 {
        if !first {
            tokio::time::sleep(interval).await;
        }
        first = false;

        let (cpu, gpu) = match client.try_get_monitor_metrics().await {
            Ok(pair) => pair,
            Err((code, msg)) => return Err(err_json(&msg, json_mode, code)),
        };

        if json_mode {
            let row = json!({
                "cpu": {
                    "temperature": cpu.temperature,
                    "frequency": cpu.frequency,
                    "power": cpu.power,
                    "fanPercent": cpu.fan_percent,
                },
                "gpu": {
                    "temperature": gpu.temperature,
                    "frequency": gpu.frequency,
                    "power": gpu.power,
                    "fanPercent": gpu.fan_percent,
                }
            });
            outln!("{row}")?;
        } else {
            outln!(
                "CPU: {:>3}°C  {:>5}MHz  {:>5}W  Fan:{:>3}%  |  GPU: {:>3}°C  {:>5}MHz  {:>5}W  Fan:{:>3}%",
                OptI32(cpu.temperature),
                OptI32(cpu.frequency),
                OptF64(cpu.power),
                OptI32(cpu.fan_percent),
                OptI32(gpu.temperature),
                OptI32(gpu.frequency),
                OptF64(gpu.power),
                OptI32(gpu.fan_percent),
            )?;
        }

        if args.count > 0 {
            remaining -= 1;
        }
    }

    Ok(())
}
