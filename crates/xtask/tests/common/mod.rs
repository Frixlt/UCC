// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(dead_code)]

use std::sync::Mutex;

use xtask::maintenance::{CmdOutput, CommandRunner};

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::PathBuf;

/// Restores file or directory permissions on drop so `TempDir` cleanup always succeeds.
#[cfg(unix)]
pub struct ChmodGuard {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl ChmodGuard {
    pub fn new(path: PathBuf, mode: u32) -> Self {
        Self { path, mode }
    }
}

#[cfg(unix)]
impl Drop for ChmodGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

pub fn env_is_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            let trimmed = v.trim();
            !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("0")
                && !trimmed.eq_ignore_ascii_case("false")
        })
        .unwrap_or(false)
}

pub fn require_non_root_or_skip(context: &str) -> bool {
    if xtask::maintenance::current_euid_is_root() {
        if env_is_truthy("CI") {
            panic!("{context}: non-root permission tests cannot be skipped in CI");
        }
        if !env_is_truthy("UCC_ALLOW_SKIP_ROOT_TESTS") {
            panic!(
                "{context}: running as root bypasses DAC permission checks; run as non-root or set UCC_ALLOW_SKIP_ROOT_TESTS=1 to explicitly allow skipping"
            );
        }
        eprintln!("skipping {context}: running as root (UCC_ALLOW_SKIP_ROOT_TESTS=1)");
        false
    } else {
        true
    }
}

pub fn xtask_bin() -> &'static str {
    env!("CARGO_BIN_EXE_xtask")
}

pub type RunnerFn = Box<dyn Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync>;

pub struct ScriptedRunner {
    calls: Mutex<Vec<(String, Vec<String>)>>,
    handler: RunnerFn,
}

pub type MockRunner = ScriptedRunner;

impl ScriptedRunner {
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            handler: Box::new(f),
        }
    }

    pub fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.calls
            .lock()
            .unwrap()
            .push((program.to_string(), args.to_vec()));
        (self.handler)(program, args)
    }

    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        _env: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        self.run(program, args)
    }
}

pub fn build_minimal_tcc_asar() -> Vec<u8> {
    let payload = concat!(
        "export const defaultFanProfiles = [\n",
        "  { name: \"Balanced\", tableCPU: [{ temp: 40, speed: 20 }, { temp: 80, speed: 80 }], tableGPU: [{ temp: 40, speed: 20 }, { temp: 80, speed: 80 }] }\n",
        "];\n",
    )
    .as_bytes();
    let header_json = serde_json::json!({
        "files": {
            "dist": {
                "files": {
                    "tuxedo-control-center": {
                        "files": {
                            "service-app": {
                                "files": {
                                    "common": {
                                        "files": {
                                            "models": {
                                                "files": {
                                                    "TccFanTable.js": {
                                                        "size": payload.len(),
                                                        "offset": "0"
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    })
    .to_string();
    let json_bytes = header_json.as_bytes();
    let json_size = json_bytes.len() as u32;
    let header_size = json_size + 8;
    let mut out = Vec::with_capacity(16 + json_bytes.len() + payload.len());
    out.extend_from_slice(&4u32.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&(json_size + 4).to_le_bytes());
    out.extend_from_slice(&json_size.to_le_bytes());
    out.extend_from_slice(json_bytes);
    out.extend_from_slice(payload);
    out
}
