// SPDX-License-Identifier: GPL-3.0-or-later
#![allow(dead_code)]

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use xtask::maintenance::{CmdOutput, CommandRunner};

#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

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

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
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
        if env_is_truthy("CI")
            || env_is_truthy("GITHUB_ACTIONS")
            || env_is_truthy("UCC_REQUIRE_NON_ROOT_TESTS")
        {
            panic!(
                "{context}: non-root permission tests cannot be skipped when CI, GITHUB_ACTIONS, or UCC_REQUIRE_NON_ROOT_TESTS is set"
            );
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

pub type RecordedCall = (String, Vec<String>, Vec<(String, String)>);
pub type RunnerFn = Box<dyn Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync>;
pub type EnvCallHook =
    Box<dyn Fn(&str, &[String], &[(&str, &str)]) -> Option<CmdOutput> + Send + Sync>;

pub struct ScriptedRunner {
    calls: Mutex<Vec<RecordedCall>>,
    scripted: Mutex<BTreeMap<String, VecDeque<CmdOutput>>>,
    handler: Option<RunnerFn>,
    on_call: Option<EnvCallHook>,
}

pub type MockRunner = ScriptedRunner;

impl Default for ScriptedRunner {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            scripted: Mutex::new(BTreeMap::new()),
            handler: None,
            on_call: None,
        }
    }
}

impl ScriptedRunner {
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(&str, &[String]) -> Result<CmdOutput, String> + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            scripted: Mutex::new(BTreeMap::new()),
            handler: Some(Box::new(f)),
            on_call: None,
        }
    }

    pub fn with_env_hook<F>(f: F) -> Self
    where
        F: Fn(&str, &[String], &[(&str, &str)]) -> Option<CmdOutput> + Send + Sync + 'static,
    {
        Self {
            calls: Mutex::new(Vec::new()),
            scripted: Mutex::new(BTreeMap::new()),
            handler: None,
            on_call: Some(Box::new(f)),
        }
    }

    pub fn push_reply(&self, prog: &str, reply: CmdOutput) {
        self.scripted
            .lock()
            .unwrap()
            .entry(prog.to_string())
            .or_default()
            .push_back(reply);
    }

    pub fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }

    pub fn recorded_calls(&self) -> Vec<(String, Vec<String>)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|(prog, args, _)| (prog.clone(), args.clone()))
            .collect()
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.run_with_env(program, args, &[])
    }

    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        envs: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        self.calls.lock().unwrap().push((
            program.to_string(),
            args.to_vec(),
            envs.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        ));
        if let Some(cb) = &self.on_call {
            if let Some(res) = cb(program, args, envs) {
                return Ok(res);
            }
        }
        if let Some(handler) = &self.handler {
            return handler(program, args);
        }
        if let Some(queue) = self.scripted.lock().unwrap().get_mut(program) {
            if let Some(res) = queue.pop_front() {
                return Ok(res);
            }
        }
        Ok(CmdOutput::ok(""))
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
