// SPDX-License-Identifier: GPL-3.0-or-later
//! Monitor command implementation.

use crate::cli::{MonitorArgs, MAX_MONITOR_INTERVAL_SECS};
use crate::client::CliClient;
use crate::format::err_json;
use crate::outln;
use serde_json::{json, Value};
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

fn update_metric_section(
    section: Option<&mut Value>,
    temperature: Option<i32>,
    frequency: Option<i32>,
    power: Option<f64>,
    fan_percent: Option<i32>,
) {
    let Some(obj) = section else {
        return;
    };
    if let Some(slot) = obj.get_mut("temperature") {
        *slot = Value::from(temperature);
    }
    if let Some(slot) = obj.get_mut("frequency") {
        *slot = Value::from(frequency);
    }
    if let Some(slot) = obj.get_mut("power") {
        *slot = Value::from(power);
    }
    if let Some(slot) = obj.get_mut("fanPercent") {
        *slot = Value::from(fan_percent);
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
    if !(1..=MAX_MONITOR_INTERVAL_SECS).contains(&args.interval) {
        return Err(err_json(
            &format!("--interval must be between 1 and {MAX_MONITOR_INTERVAL_SECS} seconds"),
            json_mode,
            1,
        ));
    }
    let mut remaining = args.count;
    let mut ticker = tokio::time::interval(Duration::from_secs(args.interval));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut json_row = json_mode.then(|| {
        json!({
            "cpu": {
                "temperature": null,
                "frequency": null,
                "power": null,
                "fanPercent": null,
            },
            "gpu": {
                "temperature": null,
                "frequency": null,
                "power": null,
                "fanPercent": null,
            },
        })
    });

    while args.count <= 0 || remaining > 0 {
        ticker.tick().await;

        let (cpu, gpu) = match client.try_get_monitor_metrics().await {
            Ok(pair) => pair,
            Err((code, msg)) => return Err(err_json(&msg, json_mode, code)),
        };

        if let Some(row) = json_row.as_mut() {
            update_metric_section(
                row.get_mut("cpu"),
                cpu.temperature,
                cpu.frequency,
                cpu.power,
                cpu.fan_percent,
            );
            update_metric_section(
                row.get_mut("gpu"),
                gpu.temperature,
                gpu.frequency,
                gpu.power,
                gpu.fan_percent,
            );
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
