// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI entry point for `ucc-stand-ui` (`--mode tui|gui-html|inspect --steps N --seed S`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::env;
use std::process::ExitCode;

use ucc_stand_ui::{build_gui_frame_model, render_gui_html, render_tui_frame, StandSession};

fn main() -> ExitCode {
    let mut mode = "tui".to_string();
    let mut steps: usize = 5;
    let mut seed: u64 = 1;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--mode" => {
                if let Some(m) = args.next() {
                    mode = m;
                }
            }
            "--steps" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<usize>().ok()) {
                    steps = v;
                }
            }
            "--seed" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u64>().ok()) {
                    seed = v;
                }
            }
            "-h" | "--help" => {
                println!(
                    "Usage: ucc-stand-ui [--mode tui|gui-html|inspect] [--steps N] [--seed S]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown argument: {other}");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut session = StandSession::new(seed, "stand-cli-session");
    if let Err(err) = session.run_steps(steps) {
        eprintln!("Simulation error: {err}");
        return ExitCode::FAILURE;
    }

    match mode.as_str() {
        "tui" => print!("{}", render_tui_frame(&session, 80)),
        "gui-html" => print!("{}", render_gui_html(&session)),
        "inspect" => match serde_json::to_string_pretty(&build_gui_frame_model(&session)) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("JSON serialization error: {err}");
                return ExitCode::FAILURE;
            }
        },
        other => {
            eprintln!("Unsupported mode `{other}` (expected tui|gui-html|inspect)");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
