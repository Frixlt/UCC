// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI entry point for `ucc-stand-ui` (`--mode tui|tui-interactive|gui-html|gui-serve|inspect --steps N --seed S --bind ADDR`).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::env;
use std::ffi::OsString;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::process::ExitCode;

use ucc_stand_ui::{
    build_gui_frame_model, render_gui_html, render_tui_frame, run_interactive_tui,
    InteractiveGuiController, InteractiveGuiServer, StandFixturePreset, StandSession,
    DEFAULT_MAX_FRAMES_PER_BRANCH,
};

const MAX_CLI_STEPS: usize = DEFAULT_MAX_FRAMES_PER_BRANCH - 1;
const USAGE: &str = "Usage: ucc-stand-ui [--mode tui|tui-interactive|gui-html|gui-serve|inspect] [--steps N] [--seed S] [--bind 127.0.0.1:8787]\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliMode {
    Tui,
    TuiInteractive,
    GuiHtml,
    GuiServe,
    Inspect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliAction {
    Help,
    Run {
        mode: CliMode,
        steps: usize,
        seed: u64,
        bind: SocketAddr,
    },
}

fn parse_cli_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<S> = args.into_iter().collect();
    if args
        .iter()
        .any(|arg| matches!(arg.as_ref(), "-h" | "--help"))
    {
        return Ok(CliAction::Help);
    }

    let mut mode_opt: Option<String> = None;
    let mut steps_str: Option<String> = None;
    let mut seed_str: Option<String> = None;
    let mut bind_str: Option<String> = None;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_ref() {
            "--mode" => {
                if mode_opt.is_some() {
                    return Err("Duplicate --mode flag".to_owned());
                }
                let Some(m) = iter.next() else {
                    return Err("Missing value for --mode".to_owned());
                };
                mode_opt = Some(m.as_ref().to_owned());
            }
            "--steps" => {
                if steps_str.is_some() {
                    return Err("Duplicate --steps flag".to_owned());
                }
                let Some(raw) = iter.next() else {
                    return Err("Missing value for --steps".to_owned());
                };
                steps_str = Some(raw.as_ref().to_owned());
            }
            "--seed" => {
                if seed_str.is_some() {
                    return Err("Duplicate --seed flag".to_owned());
                }
                let Some(raw) = iter.next() else {
                    return Err("Missing value for --seed".to_owned());
                };
                seed_str = Some(raw.as_ref().to_owned());
            }
            "--bind" => {
                if bind_str.is_some() {
                    return Err("Duplicate --bind flag".to_owned());
                }
                let Some(raw) = iter.next() else {
                    return Err("Missing value for --bind".to_owned());
                };
                bind_str = Some(raw.as_ref().to_owned());
            }
            other => return Err(format!("Unknown argument: {other}")),
        }
    }

    let mode_str = mode_opt.unwrap_or_else(|| "tui".to_string());

    let mode = match mode_str.as_str() {
        "tui" => CliMode::Tui,
        "tui-interactive" => CliMode::TuiInteractive,
        "gui-html" => CliMode::GuiHtml,
        "gui-serve" => CliMode::GuiServe,
        "inspect" => CliMode::Inspect,
        other => {
            return Err(format!(
                "Unsupported mode `{other}` (expected tui|tui-interactive|gui-html|gui-serve|inspect)"
            ));
        }
    };

    let steps = match steps_str {
        Some(raw) => {
            let parsed = raw
                .parse::<usize>()
                .map_err(|_| format!("Invalid --steps value `{raw}`"))?;
            if parsed > MAX_CLI_STEPS {
                return Err(format!(
                    "--steps {parsed} exceeds maximum allowed ({MAX_CLI_STEPS})"
                ));
            }
            parsed
        }
        None => 5,
    };

    let seed = match seed_str {
        Some(raw) => raw
            .parse::<u64>()
            .map_err(|_| format!("Invalid --seed value `{raw}`"))?,
        None => 1,
    };

    let bind_explicit = bind_str.is_some();
    let bind: SocketAddr = match bind_str {
        Some(raw) => raw
            .parse::<SocketAddr>()
            .map_err(|_| format!("Invalid --bind socket address `{raw}`"))?,
        None => "127.0.0.1:8787"
            .parse()
            .expect("valid default loopback addr"),
    };

    if bind_explicit && mode != CliMode::GuiServe {
        return Err("--bind is only valid with --mode gui-serve".to_owned());
    }
    if mode == CliMode::GuiServe && !bind.ip().is_loopback() {
        return Err(format!(
            "--bind only permits loopback addresses for --mode gui-serve, refused `{bind}`"
        ));
    }
    Ok(CliAction::Run {
        mode,
        steps,
        seed,
        bind,
    })
}

fn parse_cli_args_os<I>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = OsString>,
{
    let utf8_args = args
        .into_iter()
        .map(|arg| {
            arg.into_string().map_err(|raw| {
                format!(
                    "Invalid non-UTF-8 command-line argument: {}",
                    raw.to_string_lossy()
                )
            })
        })
        .collect::<Result<Vec<String>, String>>()?;
    parse_cli_args(utf8_args)
}

fn write_stdout_clean(bytes: &[u8]) -> ExitCode {
    let mut stdout = io::stdout().lock();
    match stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(io::stderr(), "Output error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let action = match parse_cli_args_os(env::args_os().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            let _ = writeln!(io::stderr(), "{err}");
            return ExitCode::FAILURE;
        }
    };

    let (mode, steps, seed, bind) = match action {
        CliAction::Help => return write_stdout_clean(USAGE.as_bytes()),
        CliAction::Run {
            mode,
            steps,
            seed,
            bind,
        } => (mode, steps, seed, bind),
    };

    let scenario_name = if mode == CliMode::GuiServe {
        StandFixturePreset::from_seed(seed)
            .map(StandFixturePreset::label)
            .unwrap_or("stand-cli-session")
    } else {
        "stand-cli-session"
    };
    let mut session = StandSession::new(seed, scenario_name);
    if let Err(err) = session.run_steps(steps) {
        let _ = writeln!(io::stderr(), "Simulation error: {err}");
        return ExitCode::FAILURE;
    }

    match mode {
        CliMode::Tui => write_stdout_clean(render_tui_frame(&session, 80).as_bytes()),
        CliMode::TuiInteractive => {
            // Stay on the primary screen (use_ansi = false) in the cooked-mode CLI REPL so
            // SIGINT (Ctrl-C) / SIGTERM never leaves the user's terminal stranded in alt-screen.
            let stdin = io::stdin();
            let stdout = io::stdout();
            match run_interactive_tui(&mut session, stdin.lock(), stdout.lock(), 80, false) {
                Ok(_) => ExitCode::SUCCESS,
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
                Err(err) => {
                    let _ = writeln!(io::stderr(), "Interactive TUI error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliMode::GuiHtml => write_stdout_clean(render_gui_html(&session).as_bytes()),
        CliMode::GuiServe => {
            let controller = InteractiveGuiController::from_session(session);
            let mut server = match InteractiveGuiServer::bind(bind, controller) {
                Ok(server) => server,
                Err(err) => {
                    let _ = writeln!(io::stderr(), "Failed to bind GUI server: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Ok(bound) = server.local_addr() {
                let _ = writeln!(
                    io::stderr(),
                    "UCC Stand Interactive GUI listening on http://{bound}/"
                );
            }
            match server.serve_forever() {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    let _ = writeln!(io::stderr(), "GUI server error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        CliMode::Inspect => {
            let model = build_gui_frame_model(&session);
            let mut writer = io::BufWriter::with_capacity(64 * 1024, io::stdout().lock());
            if let Err(err) = serde_json::to_writer_pretty(&mut writer, &model) {
                if err.io_error_kind() == Some(io::ErrorKind::BrokenPipe) {
                    return ExitCode::SUCCESS;
                }
                let _ = writeln!(io::stderr(), "JSON serialization error: {err}");
                return ExitCode::FAILURE;
            }
            match writer.write_all(b"\n").and_then(|()| writer.flush()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
                Err(err) => {
                    let _ = writeln!(io::stderr(), "Output error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_arg_validation_rejects_missing_and_invalid_values() {
        assert!(parse_cli_args(["--mode"]).is_err());
        assert!(parse_cli_args(["--mode", "invalid"]).is_err());
        assert!(parse_cli_args(["--steps"]).is_err());
        assert!(parse_cli_args(["--steps", "abc"]).is_err());
        assert!(parse_cli_args(["--steps", &DEFAULT_MAX_FRAMES_PER_BRANCH.to_string()]).is_err());
        assert!(parse_cli_args(["--seed"]).is_err());
        assert!(parse_cli_args(["--seed", "-1"]).is_err());
        assert!(parse_cli_args(["--unknown"]).is_err());
        assert!(parse_cli_args(["--bind"]).is_err());
        assert!(parse_cli_args(["--mode", "gui-serve", "--bind", "not-an-addr"]).is_err());
        assert!(parse_cli_args(["--mode", "gui-serve", "--bind", "0.0.0.0:8787"]).is_err());
        assert!(parse_cli_args(["--mode", "gui-serve", "--bind", "192.168.1.10:8787"]).is_err());
        assert!(
            parse_cli_args(["--mode", "gui-serve", "--bind", "[::]:8787"])
                .unwrap_err()
                .contains("loopback")
        );
        assert!(parse_cli_args(["--mode", "tui", "--bind", "127.0.0.1:9000"]).is_err());
        assert!(parse_cli_args(["--mode", "tui", "--mode", "gui-html"])
            .unwrap_err()
            .contains("Duplicate --mode"));
        assert!(parse_cli_args(["--steps", "1", "--steps", "2"])
            .unwrap_err()
            .contains("Duplicate --steps"));
        assert!(parse_cli_args(["--seed", "1", "--seed", "2"])
            .unwrap_err()
            .contains("Duplicate --seed"));
        assert!(parse_cli_args([
            "--mode",
            "gui-serve",
            "--bind",
            "127.0.0.1:8787",
            "--bind",
            "127.0.0.1:8788",
        ])
        .unwrap_err()
        .contains("Duplicate --bind"));
    }

    #[test]
    fn cli_arg_validation_accepts_valid_modes_and_help() {
        assert_eq!(parse_cli_args(["--help"]).unwrap(), CliAction::Help);
        assert_eq!(parse_cli_args(["-h"]).unwrap(), CliAction::Help);
        assert_eq!(
            parse_cli_args(["--mode", "invalid", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--steps", "invalid", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--seed", "invalid", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--bind", "invalid", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--unknown", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--unknown", "-h"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--mode", "tui", "--mode", "gui-html", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--steps", "1", "--steps", "2", "-h"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--mode", "--help"]).unwrap(),
            CliAction::Help
        );
        assert_eq!(
            parse_cli_args(["--steps", "0"]).unwrap(),
            CliAction::Run {
                mode: CliMode::Tui,
                steps: 0,
                seed: 1,
                bind: "127.0.0.1:8787".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_cli_args(["--mode", "tui-interactive"]).unwrap(),
            CliAction::Run {
                mode: CliMode::TuiInteractive,
                steps: 5,
                seed: 1,
                bind: "127.0.0.1:8787".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_cli_args(["--mode", "gui-serve", "--bind", "127.0.0.1:0"]).unwrap(),
            CliAction::Run {
                mode: CliMode::GuiServe,
                steps: 5,
                seed: 1,
                bind: "127.0.0.1:0".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_cli_args(["--mode", "gui-html", "--steps", "10", "--seed", "42"]).unwrap(),
            CliAction::Run {
                mode: CliMode::GuiHtml,
                steps: 10,
                seed: 42,
                bind: "127.0.0.1:8787".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_cli_args(["--mode", "inspect", "--steps", &MAX_CLI_STEPS.to_string()]).unwrap(),
            CliAction::Run {
                mode: CliMode::Inspect,
                steps: MAX_CLI_STEPS,
                seed: 1,
                bind: "127.0.0.1:8787".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_cli_args([
                "--mode",
                "gui-serve",
                "--bind",
                "[::1]:9000",
                "--seed",
                "99"
            ])
            .unwrap(),
            CliAction::Run {
                mode: CliMode::GuiServe,
                steps: 5,
                seed: 99,
                bind: "[::1]:9000".parse().unwrap(),
            }
        );
        assert_eq!(
            parse_cli_args_os([OsString::from("--mode"), OsString::from("tui")]).unwrap(),
            CliAction::Run {
                mode: CliMode::Tui,
                steps: 5,
                seed: 1,
                bind: "127.0.0.1:8787".parse().unwrap(),
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn cli_arg_validation_rejects_non_utf8_os_args_without_panicking() {
        use std::os::unix::ffi::OsStringExt;

        let bad_arg = OsString::from_vec(vec![b'-', b'-', 0xff, 0xfe]);
        let err = parse_cli_args_os([OsString::from("--mode"), bad_arg]).unwrap_err();
        assert!(err.contains("non-UTF-8"));
    }
}
