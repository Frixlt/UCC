// SPDX-License-Identifier: GPL-3.0-or-later

//! Maintenance, deployment, offline import, desktop transition, gallery, and
//! parser-check workflows ported to pure Rust (`M11.1–M11.4`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use ucc_config::{
    convert_offline_import, desktop_preferences, merge_tcc, read_tcc_fan_presets,
    write_offline_import_bundle, OfflineUserData,
};

use crate::sha256_reader;
#[cfg(unix)]
use crate::{o_nofollow_flag, o_nonblock_flag};

pub const OLD_UNITS: [&str; 3] = ["tccd-sleep.service", "tccd.service", "tuxedo-power.service"];
pub const NEW_UNITS: [&str; 2] = ["uccd.service", "uccd-sleep.service"];
pub const PACKAGE_NAME: &str = "ucc-rusted";

pub const DESKTOP_FILES: [&str; 3] = [
    ".config/autostart/control-center.desktop",
    ".config/UniwillControlCenter/desktop.conf",
    ".config/UniwillControlCenter/appearance.conf",
];

/// Background user units started on activation under ADR-01 / ADR-03:
/// `ucc-gui` runs on demand rather than as a permanent session service.
pub const DESKTOP_ACTIVATE_UNITS: [&str; 2] =
    ["ucc-desktop-tray.service", "ucc-session-agent.service"];

/// Default installation directory for packaged systemd user units.
pub const USER_SYSTEMD_UNIT_DIR: &str = "/usr/lib/systemd/user";

/// Packaged systemd user unit filenames and their repository-relative source paths.
pub const USER_SYSTEMD_UNITS: [(&str, &str); 2] = [
    (
        "ucc-desktop-tray.service",
        "packaging/systemd/ucc-desktop-tray.service",
    ),
    (
        "ucc-session-agent.service",
        "packaging/systemd/ucc-session-agent.service",
    ),
];

/// All user units stopped cleanly on desktop restore.
pub const DESKTOP_STOP_UNITS: [&str; 3] = [
    "ucc-desktop-tray.service",
    "ucc-session-agent.service",
    "ucc-gui.service",
];

pub const GALLERY_PAGES: [&str; 11] = [
    "overview",
    "profiles",
    "cooler-settings",
    "watercool-settings",
    "monitor",
    "lighting",
    "about",
    "power-devices",
    "experimental",
    "battery-processes",
    "driver-warning",
];

/// Captured process output returned by [`CommandRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CmdOutput {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            status: 0,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    pub fn fail(status: i32, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stdout: String::new(),
            stderr: stderr.into(),
        }
    }
}

/// Abstraction over external system tools (`systemctl`, `pacman`, `cmake`, etc.)
/// so deployment and transition workflows can be tested end-to-end without root.
pub trait CommandRunner {
    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        envs: &[(&str, &str)],
    ) -> Result<CmdOutput, String>;

    fn run(&self, program: &str, args: &[String]) -> Result<CmdOutput, String> {
        self.run_with_env(program, args, &[])
    }
}

/// Production [`CommandRunner`] delegating to `std::process::Command`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run_with_env(
        &self,
        program: &str,
        args: &[String],
        envs: &[(&str, &str)],
    ) -> Result<CmdOutput, String> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd
            .output()
            .map_err(|e| format!("Failed to spawn {program}: {e}"))?;
        Ok(CmdOutput {
            status: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

fn run_checked(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Result<CmdOutput, String> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let res = runner.run_with_env(program, &owned, envs)?;
    if res.status != 0 {
        let out_tail: String = res
            .stdout
            .chars()
            .rev()
            .take(2000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        let err_tail: String = res
            .stderr
            .chars()
            .rev()
            .take(2000)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        return Err(format!(
            "Command failed ({}): {program} {}\n{out_tail}{err_tail}",
            res.status,
            owned.join(" ")
        ));
    }
    Ok(res)
}

fn run_unchecked(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
) -> Result<CmdOutput, String> {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    runner.run(program, &owned)
}

fn read_json_value(path: &Path) -> Result<Value, String> {
    let raw = crate::read_regular_to_string_nofollow(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))
}

fn read_regular_json<T: serde::de::DeserializeOwned>(path: &Path, ctx: &str) -> Result<T, String> {
    let raw = crate::read_regular_to_string_nofollow(path).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidInput {
            return format!("Refusing to read non-regular file {}", path.display());
        }
        format!("Failed {ctx} {}: {e}", path.display())
    })?;
    serde_json::from_str(&raw).map_err(|e| format!("Invalid JSON in {}: {e}", path.display()))
}

fn open_regular_file_nofollow(
    path: &Path,
    open_ctx: &str,
    non_regular_verb: &str,
) -> Result<(fs::File, fs::Metadata), String> {
    crate::open_regular_file_nofollow(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return format!("Refusing to {non_regular_verb} symlink {}", path.display());
        }
        if e.kind() == io::ErrorKind::InvalidInput {
            let msg = e.to_string();
            if msg.contains("symlink") {
                return format!("Refusing to {non_regular_verb} symlink {}", path.display());
            }
            return format!(
                "Refusing to {non_regular_verb} non-regular file {}",
                path.display()
            );
        }
        format!("Failed {open_ctx} {}: {e}", path.display())
    })
}

fn copy_open_regular_file_atomic(
    src_file: &mut fs::File,
    src_meta: &fs::Metadata,
    dst: &Path,
) -> Result<(), String> {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        src_meta.permissions().mode() & 0o777
    };
    #[cfg(not(unix))]
    let mode: u32 = {
        let _ = src_meta;
        0o644
    };
    crate::atomic_write_with(dst, Some(mode), |dst_file| {
        io::copy(src_file, dst_file).map(|_| ())
    })
    .map_err(|e| format!("Restore copy failed for {}: {e}", dst.display()))
}

fn copy_regular_file_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    let (mut src_file, src_meta) =
        open_regular_file_nofollow(src, "opening for restore copy", "copy")?;
    copy_open_regular_file_atomic(&mut src_file, &src_meta, dst)
}

fn write_private_file(path: &Path, content: &str, mode: u32) -> Result<(), String> {
    crate::atomic_write_bytes(path, content.as_bytes(), Some(mode))
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))
}

fn set_path_mode(path: &Path, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(o_nofollow_flag() | o_nonblock_flag());
        let file = opts
            .open(path)
            .map_err(|e| format!("Failed to open {} for chmod: {e}", path.display()))?;
        file.set_permissions(fs::Permissions::from_mode(mode))
            .map_err(|e| format!("Failed to chmod {}: {e}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

#[cfg(any(unix, test))]
fn check_trusted_root_dir_meta(path: &Path, uid: u32, mode: u32) -> Result<(), String> {
    let perms = mode & 0o777;
    if uid != 0 || (perms & 0o022) != 0 {
        return Err(format!(
            "Refusing untrusted root-owned directory {} (uid={uid}, mode={perms:04o}; expected uid=0 without group/other write bits)",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(any(unix, test))]
fn check_private_root_dir_meta(path: &Path, uid: u32, mode: u32) -> Result<(), String> {
    check_trusted_root_dir_meta(path, uid, mode)?;
    let perms = mode & 0o777;
    if (perms & 0o077) != 0 {
        return Err(format!(
            "Refusing non-private root-owned directory {} (uid={uid}, mode={perms:04o}; expected mode without group/other bits)",
            path.display()
        ));
    }
    Ok(())
}

fn ensure_dst_dir_not_symlink(dst: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dst) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => Err(format!(
            "Refusing to use non-directory or symlink destination {}",
            dst.display()
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Stat failed on {}: {e}", dst.display())),
    }
}

const MAX_COPY_DIR_DEPTH: usize = 64;

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    copy_dir_recursive_inner(src, dst, 0)
}

fn copy_dir_recursive_inner(src: &Path, dst: &Path, depth: usize) -> Result<(), String> {
    if depth > MAX_COPY_DIR_DEPTH {
        return Err(format!(
            "Refusing to recursively copy {} beyond depth limit ({MAX_COPY_DIR_DEPTH})",
            src.display()
        ));
    }
    let src_dir_meta =
        fs::symlink_metadata(src).map_err(|e| format!("Stat failed on {}: {e}", src.display()))?;
    if src_dir_meta.file_type().is_symlink() || !src_dir_meta.is_dir() {
        return Err(format!(
            "Refusing to recursively copy non-directory or symlink {}",
            src.display()
        ));
    }
    ensure_dst_dir_not_symlink(dst)?;
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let mut dir_builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir_builder.mode(0o700);
    }
    match dir_builder.create(dst) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            ensure_dst_dir_not_symlink(dst)?;
        }
        Err(e) => return Err(format!("Failed to create {}: {e}", dst.display())),
    }
    #[cfg(unix)]
    {
        ensure_dst_dir_not_symlink(dst)?;
        set_path_mode(dst, 0o700)?;
    }
    for entry in fs::read_dir(src).map_err(|e| format!("Failed to read {}: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("Dir entry error in {}: {e}", src.display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("Stat failed on {}: {e}", src_path.display()))?;
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src_path)
                    .map_err(|e| format!("read_link failed on {}: {e}", src_path.display()))?;
                crate::atomic_symlink(&target, &dst_path).map_err(|e| {
                    format!("symlink replace failed on {}: {e}", dst_path.display())
                })?;
            }
        } else if meta.is_dir() {
            ensure_dst_dir_not_symlink(&dst_path)?;
            copy_dir_recursive_inner(&src_path, &dst_path, depth + 1)?;
        } else if meta.is_file() {
            copy_regular_file_atomic(&src_path, &dst_path)?;
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure_dst_dir_not_symlink(dst)?;
        set_path_mode(dst, src_dir_meta.permissions().mode() & 0o777)?;
    }
    #[cfg(not(unix))]
    let _ = src_dir_meta;
    Ok(())
}

fn file_sha256(path: &Path) -> Result<String, String> {
    let (file, _) = open_regular_file_nofollow(path, "to hash", "hash")?;
    let (_, digest) =
        sha256_reader(file).map_err(|e| format!("Failed to hash {}: {e}", path.display()))?;
    Ok(digest)
}

fn create_private_dir(path: &Path, ctx: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("{ctx} parent {}: {e}", parent.display()))?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|e| format!("{ctx} {}: {e}", path.display()))?;
    set_path_mode(path, 0o700)?;
    Ok(())
}

fn ensure_dir_with_mode(
    path: &Path,
    mode: u32,
    check_trusted_root: bool,
    label: &str,
) -> Result<(), String> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(mode);
    }
    match builder.create(path) {
        Ok(()) => {
            set_path_mode(path, mode)?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)
                .map_err(|e| format!("Failed inspecting {label} {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "{label} is not a real directory: {}",
                    path.display()
                ));
            }
            #[cfg(unix)]
            if check_trusted_root {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                check_trusted_root_dir_meta(path, meta.uid(), meta.permissions().mode())?;
            }
            #[cfg(not(unix))]
            let _ = check_trusted_root;
            Ok(())
        }
        Err(err) => Err(format!("Failed creating {label} {}: {err}", path.display())),
    }
}

fn ensure_deployments_root(root: &Path, deployments_root: &Path) -> Result<(), String> {
    let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let is_real_root = cfg!(unix) && canonical_root == Path::new("/");

    #[cfg(unix)]
    if is_real_root {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if let Some(ucc_parent) = deployments_root.parent() {
            match fs::symlink_metadata(ucc_parent) {
                Ok(parent_meta) => {
                    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
                        return Err(format!(
                            "Deployments parent directory is not a real directory: {}",
                            ucc_parent.display()
                        ));
                    }
                    check_trusted_root_dir_meta(
                        ucc_parent,
                        parent_meta.uid(),
                        parent_meta.permissions().mode(),
                    )?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if let Some(var_lib) = ucc_parent.parent() {
                        let vl_meta = fs::symlink_metadata(var_lib).map_err(|err| {
                            format!(
                                "Failed inspecting parent directory {}: {err}",
                                var_lib.display()
                            )
                        })?;
                        if vl_meta.file_type().is_symlink() || !vl_meta.is_dir() {
                            return Err(format!(
                                "Parent directory is not a real directory: {}",
                                var_lib.display()
                            ));
                        }
                        check_trusted_root_dir_meta(
                            var_lib,
                            vl_meta.uid(),
                            vl_meta.permissions().mode(),
                        )?;
                    }
                    ensure_dir_with_mode(ucc_parent, 0o755, true, "Deployments parent directory")?;
                }
                Err(e) => {
                    return Err(format!(
                        "Failed inspecting deployments parent directory {}: {e}",
                        ucc_parent.display()
                    ));
                }
            }
        }
    }

    if !is_real_root {
        if let Some(parent) = deployments_root
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed creating deployments parent directory {}: {e}",
                    parent.display()
                )
            })?;
        }
    }

    match fs::symlink_metadata(deployments_root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "Deployments directory is not a real directory: {}",
                    deployments_root.display()
                ));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure_dir_with_mode(
                deployments_root,
                0o700,
                is_real_root,
                "Deployments directory",
            )?;
        }
        Err(e) => {
            return Err(format!(
                "Failed inspecting deployments directory {}: {e}",
                deployments_root.display()
            ));
        }
    }

    #[cfg(unix)]
    if is_real_root {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let canonical_deployments = fs::canonicalize(deployments_root).map_err(|e| {
            format!(
                "Failed resolving deployments directory {}: {e}",
                deployments_root.display()
            )
        })?;
        if let Some(parent_dir) = canonical_deployments.parent() {
            let parent_meta = fs::symlink_metadata(parent_dir).map_err(|e| {
                format!(
                    "Failed inspecting deployments parent directory {}: {e}",
                    parent_dir.display()
                )
            })?;
            check_trusted_root_dir_meta(
                parent_dir,
                parent_meta.uid(),
                parent_meta.permissions().mode(),
            )?;
        }
        let deployments_meta = fs::symlink_metadata(&canonical_deployments).map_err(|e| {
            format!(
                "Failed inspecting deployments directory {}: {e}",
                canonical_deployments.display()
            )
        })?;
        let deployments_mode = deployments_meta.permissions().mode();
        check_trusted_root_dir_meta(
            &canonical_deployments,
            deployments_meta.uid(),
            deployments_mode,
        )?;
        if (deployments_mode & 0o077) != 0 {
            set_path_mode(&canonical_deployments, 0o700)?;
            let tightened_meta = fs::symlink_metadata(&canonical_deployments).map_err(|e| {
                format!(
                    "Failed inspecting deployments directory {}: {e}",
                    canonical_deployments.display()
                )
            })?;
            check_private_root_dir_meta(
                &canonical_deployments,
                tightened_meta.uid(),
                tightened_meta.permissions().mode(),
            )?;
        }
    }

    #[cfg(unix)]
    if !is_real_root {
        use std::os::unix::fs::PermissionsExt;
        let deployments_meta = fs::symlink_metadata(deployments_root).map_err(|e| {
            format!(
                "Failed inspecting deployments directory {}: {e}",
                deployments_root.display()
            )
        })?;
        if (deployments_meta.permissions().mode() & 0o077) != 0 {
            set_path_mode(deployments_root, 0o700)?;
            let tightened_meta = fs::symlink_metadata(deployments_root).map_err(|e| {
                format!(
                    "Failed inspecting deployments directory {}: {e}",
                    deployments_root.display()
                )
            })?;
            let perms = tightened_meta.permissions().mode() & 0o777;
            if (perms & 0o077) != 0 {
                return Err(format!(
                    "Refusing non-private deployments directory {} (mode={perms:04o}; expected mode without group/other bits)",
                    deployments_root.display()
                ));
            }
        }
    }

    Ok(())
}

fn create_unique_temp_dir_with<F>(path: &Path, mut next_candidate: F) -> Result<PathBuf, String>
where
    F: FnMut(&Path) -> PathBuf,
{
    const MAX_ATTEMPTS: usize = 64;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    for attempt in 0..MAX_ATTEMPTS {
        let tmp = next_candidate(path);
        match builder.create(&tmp) {
            Ok(()) => {
                set_path_mode(&tmp, 0o700)?;
                return Ok(tmp);
            }
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists && attempt + 1 < MAX_ATTEMPTS =>
            {
                continue;
            }
            Err(err) => {
                return Err(format!(
                    "Failed creating unique temporary directory for {}: {err}",
                    path.display()
                ));
            }
        }
    }
    unreachable!("loop returns on final attempt")
}

fn create_unique_temp_dir(path: &Path) -> Result<PathBuf, String> {
    create_unique_temp_dir_with(path, crate::unique_temp_path)
}

struct DirLockGuard(fs::File);

impl Drop for DirLockGuard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Acquires an exclusive non-blocking inter-process `flock(LOCK_EX | LOCK_NB)` guard
/// scoped to `dir` so concurrent operations cannot race.
fn acquire_dir_lock(dir: &Path, label: &str) -> Result<DirLockGuard, String> {
    #[cfg(unix)]
    let (lock_path, file) = {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = fs::OpenOptions::new();
        opts.read(true)
            .custom_flags(o_nofollow_flag() | o_nonblock_flag());
        let dir_file = opts.open(dir).map_err(|e| {
            format!(
                "Failed opening {label} directory {} for locking: {e}",
                dir.display()
            )
        })?;
        let meta = dir_file.metadata().map_err(|e| {
            format!(
                "Failed inspecting {label} directory {} for locking: {e}",
                dir.display()
            )
        })?;
        if !meta.is_dir() {
            return Err(format!(
                "{label} lock target is not a directory: {}",
                dir.display()
            ));
        }
        (dir.to_path_buf(), dir_file)
    };
    #[cfg(not(unix))]
    let (lock_path, file) = {
        let lock_file_name = format!(
            ".ucc-{}.lock",
            label.replace(|c: char| !c.is_ascii_alphanumeric(), "-")
        );
        let lock_path = dir.parent().unwrap_or(dir).join(lock_file_name);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(&lock_path)
            .map_err(|e| format!("Failed opening {label} lock {}: {e}", lock_path.display()))?;
        (lock_path, file)
    };
    match file.try_lock() {
        Ok(()) => Ok(DirLockGuard(file)),
        Err(fs::TryLockError::WouldBlock) => Err(format!(
            "Another UCC {label} operation is already in progress (lock held: {})",
            lock_path.display()
        )),
        Err(fs::TryLockError::Error(e)) => Err(format!(
            "Failed acquiring exclusive lock on {}: {e}",
            lock_path.display()
        )),
    }
}

fn copy_private_regular_file(src: &Path, dst: &Path) -> Result<(), String> {
    let (mut src_file, _) = open_regular_file_nofollow(src, "opening for private copy", "copy")?;
    crate::atomic_write_with(dst, Some(0o600), |dst_file| {
        io::copy(&mut src_file, dst_file).map(|_| ())
    })
    .map_err(|e| format!("Failed copying {} to {}: {e}", src.display(), dst.display()))
}

fn copy_private_regular_file_with_sha256(src: &Path, dst: &Path) -> Result<String, String> {
    let (src_file, _) = open_regular_file_nofollow(src, "opening for private copy", "copy")?;
    crate::atomic_write_with(dst, Some(0o600), |dst_file| {
        let tee = crate::TeeReader::new(src_file, dst_file);
        sha256_reader(tee).map(|(_, d)| d)
    })
    .map_err(|e| format!("Failed copying {} to {}: {e}", src.display(), dst.display()))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn current_euid_is_root() -> bool {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("Uid:"))
                .and_then(|line| line.split_whitespace().nth(2))
                .and_then(|uid| uid.parse::<u32>().ok())
        })
        == Some(0)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
pub fn current_euid_is_root() -> bool {
    Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        == Some(0)
}

#[cfg(not(unix))]
pub fn current_euid_is_root() -> bool {
    false
}

fn unix_secs_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn format_utc_stamp(secs: u64) -> String {
    // Civil date conversion (Howard Hinnant's algorithm) for `YYYYMMDDTHHMMSSZ`.
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}{m:02}{d:02}T{hour:02}{minute:02}{second:02}Z")
}

// ---------------------------------------------------------------------------
// 1. Offline import (`import-offline`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ImportOfflineArgs {
    pub data_dir: PathBuf,
    pub output_dir: PathBuf,
    pub capabilities: PathBuf,
    pub settings: Option<PathBuf>,
    pub tcc_dir: Option<PathBuf>,
    pub tcc_archive: Option<PathBuf>,
    pub brightness: Option<i64>,
}

pub fn run_import_offline(args: &ImportOfflineArgs) -> Result<Value, String> {
    if args.tcc_archive.is_some() && args.tcc_dir.is_none() {
        return Err("--tcc-archive requires --tcc-dir".to_string());
    }
    let data =
        OfflineUserData::from_dir(&args.data_dir).map_err(|e| format!("Import failed: {e}"))?;
    let mut baseline = match &args.settings {
        Some(path) => read_json_value(path)?,
        None => json!({}),
    };
    let mut tcc_report: Option<Value> = None;
    if let Some(tcc_dir) = &args.tcc_dir {
        let tcc_settings = read_json_value(&tcc_dir.join("settings"))?;
        let tcc_profiles = read_json_value(&tcc_dir.join("profiles"))?;
        let presets = match &args.tcc_archive {
            Some(archive) => {
                read_tcc_fan_presets(archive).map_err(|e| format!("Import failed: {e}"))?
            }
            None => BTreeMap::new(),
        };
        let (merged, report) = merge_tcc(&baseline, &tcc_settings, &tcc_profiles, &presets)
            .map_err(|e| format!("Import failed: {e}"))?;
        baseline = merged;
        tcc_report = Some(report);
    }
    let capabilities = read_json_value(&args.capabilities)?;
    let mut output = convert_offline_import(&data, &baseline, &capabilities, args.brightness)
        .map_err(|e| format!("Import failed: {e}"))?;
    if let Some(tcc_rep) = tcc_report {
        if let Some(obj) = output.report.as_object_mut() {
            obj.insert("tccImport".to_string(), tcc_rep);
        }
    }
    let preferences = desktop_preferences(&data).map_err(|e| format!("Import failed: {e}"))?;
    write_offline_import_bundle(&args.output_dir, &output, &preferences)
        .map_err(|e| format!("Import failed: {e}"))?;
    Ok(output.report)
}

pub fn parse_import_offline_args(args: &[String]) -> Result<ImportOfflineArgs, String> {
    let mut positional = Vec::new();
    let mut capabilities = None;
    let mut settings = None;
    let mut tcc_dir = None;
    let mut tcc_archive = None;
    let mut brightness = None;

    let require_non_empty = |raw: &str, label: &str| -> Result<PathBuf, String> {
        if raw.is_empty() {
            return Err(format!("{label} must not be empty"));
        }
        Ok(PathBuf::from(raw))
    };

    let mut after_double_dash = false;
    let mut i = 0;
    while i < args.len() {
        if after_double_dash {
            let label = if positional.is_empty() {
                "<data-dir>"
            } else {
                "<output-dir>"
            };
            positional.push(require_non_empty(&args[i], label)?);
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                after_double_dash = true;
            }
            "--capabilities" => {
                if capabilities.is_some() {
                    return Err("Duplicate --capabilities flag".to_string());
                }
                i += 1;
                let raw = args.get(i).ok_or("--capabilities requires a path")?;
                capabilities = Some(require_non_empty(raw, "--capabilities")?);
            }
            "--settings" => {
                if settings.is_some() {
                    return Err("Duplicate --settings flag".to_string());
                }
                i += 1;
                let raw = args.get(i).ok_or("--settings requires a path")?;
                settings = Some(require_non_empty(raw, "--settings")?);
            }
            "--tcc-dir" => {
                if tcc_dir.is_some() {
                    return Err("Duplicate --tcc-dir flag".to_string());
                }
                i += 1;
                let raw = args.get(i).ok_or("--tcc-dir requires a path")?;
                tcc_dir = Some(require_non_empty(raw, "--tcc-dir")?);
            }
            "--tcc-archive" => {
                if tcc_archive.is_some() {
                    return Err("Duplicate --tcc-archive flag".to_string());
                }
                i += 1;
                let raw = args.get(i).ok_or("--tcc-archive requires a path")?;
                tcc_archive = Some(require_non_empty(raw, "--tcc-archive")?);
            }
            "--brightness" => {
                if brightness.is_some() {
                    return Err("Duplicate --brightness flag".to_string());
                }
                i += 1;
                let raw = args.get(i).ok_or("--brightness requires an integer")?;
                brightness = Some(
                    raw.parse::<i64>()
                        .map_err(|_| format!("Invalid --brightness value: {raw}"))?,
                );
            }
            other if other.starts_with('-') => {
                return Err(format!("Unknown import-offline flag: {other}"));
            }
            other => {
                let label = if positional.is_empty() {
                    "<data-dir>"
                } else {
                    "<output-dir>"
                };
                positional.push(require_non_empty(other, label)?);
            }
        }
        i += 1;
    }

    if positional.len() != 2 {
        return Err(
            "Usage: cargo xtask import-offline <data-dir> <output-dir> --capabilities <path> [--settings <path>] [--tcc-dir <dir>] [--tcc-archive <asar>] [--brightness <n>]".to_string(),
        );
    }

    Ok(ImportOfflineArgs {
        data_dir: positional.remove(0),
        output_dir: positional.remove(0),
        capabilities: capabilities.ok_or("--capabilities is required")?,
        settings,
        tcc_dir,
        tcc_archive,
        brightness,
    })
}

// ---------------------------------------------------------------------------
// 2. Prepare deployment (`maintenance prepare-deployment`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PrepareDeploymentArgs {
    pub build_dir: PathBuf,
    pub data_dir: PathBuf,
    pub tcc_dir: PathBuf,
    pub tcc_archive: PathBuf,
    pub normal_tests: PathBuf,
    pub preview_tests: PathBuf,
    pub sysfs_leds: PathBuf,
    pub allow_gui_audit_failure: bool,
    pub output_dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JUnitSummary {
    pub total: usize,
    pub failed_names: Vec<String>,
}

fn find_xml_tag_end(xml: &str, tag_start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut i = tag_start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        i += 1;
    }
    None
}

/// Matches an XML 1.0 closing tag `</{tag_name}{S?}>` starting at `xml[start..]`,
/// returning the byte offset immediately after `>` on match.
fn match_xml_close_tag(xml: &str, start: usize, tag_name: &str) -> Option<usize> {
    let rest = xml.get(start..)?;
    let after_prefix = rest.strip_prefix("</")?.strip_prefix(tag_name)?;
    let bytes = after_prefix.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) == Some(&b'>') {
        Some(start + 2 + tag_name.len() + i + 1)
    } else {
        None
    }
}

fn find_close_tag_skipping_special(
    xml: &str,
    start: usize,
    tag_name: &str,
    path: &Path,
) -> Result<Option<(usize, usize)>, String> {
    let mut pos = start;
    while let Some(rel) = xml[pos..].find('<') {
        let lt = pos + rel;
        if xml[lt..].starts_with("<![CDATA[") {
            let end = xml[lt + 9..]
                .find("]]>")
                .ok_or_else(|| format!("Unterminated CDATA section in {}", path.display()))?;
            pos = lt + 9 + end + 3;
        } else if xml[lt..].starts_with("<!--") {
            let end = xml[lt + 4..]
                .find("-->")
                .ok_or_else(|| format!("Unterminated XML comment in {}", path.display()))?;
            pos = lt + 4 + end + 3;
        } else if xml[lt..].starts_with("<?") {
            let end = xml[lt + 2..].find("?>").ok_or_else(|| {
                format!(
                    "Unterminated XML processing instruction in {}",
                    path.display()
                )
            })?;
            pos = lt + 2 + end + 2;
        } else if let Some(close_end) = match_xml_close_tag(xml, lt, tag_name) {
            return Ok(Some((lt, close_end)));
        } else {
            pos = lt + 1;
        }
    }
    Ok(None)
}

/// Parses JUnit XML `<testcase>` elements without external XML dependencies.
pub fn parse_junit_xml(path: &Path) -> Result<JUnitSummary, String> {
    let xml = crate::read_regular_to_string_nofollow(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    if !xml.trim_start().starts_with('<') {
        return Err(format!("Malformed XML in {}", path.display()));
    }

    let mut total = 0_usize;
    let mut failed_names = Vec::new();
    let mut saw_suite_root = false;
    let mut open_testsuites = 0_usize;
    let mut suite_stack: Vec<(usize, usize)> = Vec::new();
    let mut declared_testsuites_failures = 0_usize;
    let mut declared_testsuite_failures_sum = 0_usize;
    let mut pos = 0_usize;
    while let Some(rel) = xml[pos..].find('<') {
        let tag_start = pos + rel;
        if xml[tag_start..].starts_with("<![CDATA[") {
            let end = xml[tag_start + 9..]
                .find("]]>")
                .ok_or_else(|| format!("Unterminated CDATA section in {}", path.display()))?;
            pos = tag_start + 9 + end + 3;
            continue;
        }
        if xml[tag_start..].starts_with("<!--") {
            let end = xml[tag_start + 4..]
                .find("-->")
                .ok_or_else(|| format!("Unterminated XML comment in {}", path.display()))?;
            pos = tag_start + 4 + end + 3;
            continue;
        }
        if xml[tag_start..].starts_with("<?") {
            let end = xml[tag_start + 2..].find("?>").ok_or_else(|| {
                format!(
                    "Unterminated XML processing instruction in {}",
                    path.display()
                )
            })?;
            pos = tag_start + 2 + end + 2;
            continue;
        }
        if let Some(close_end) = match_xml_close_tag(&xml, tag_start, "testsuites") {
            if open_testsuites == 0 {
                return Err(format!("Unexpected </testsuites> in {}", path.display()));
            }
            open_testsuites -= 1;
            pos = close_end;
            continue;
        }
        if let Some(close_end) = match_xml_close_tag(&xml, tag_start, "testsuite") {
            let Some((declared, observed)) = suite_stack.pop() else {
                return Err(format!("Unexpected </testsuite> in {}", path.display()));
            };
            if declared > observed {
                return Err(format!(
                    "JUnit suite-level failures/errors ({declared}) exceed testcase failures ({observed}) in {}",
                    path.display()
                ));
            }
            if let Some(parent) = suite_stack.last_mut() {
                parent.1 = parent.1.saturating_add(observed);
            }
            pos = close_end;
            continue;
        }
        if xml[tag_start..].starts_with("<testsuites") {
            let after_kw = tag_start + "<testsuites".len();
            let next_b = xml.as_bytes().get(after_kw).copied().unwrap_or(0);
            if next_b.is_ascii_whitespace() || next_b == b'>' || next_b == b'/' {
                let open_end = find_xml_tag_end(&xml, tag_start).ok_or_else(|| {
                    format!("Unterminated <testsuites> tag in {}", path.display())
                })?;
                let open_tag = &xml[tag_start..=open_end];
                saw_suite_root = true;
                let f_cnt = parse_optional_xml_usize_attr(open_tag, "failures", path)?;
                let e_cnt = parse_optional_xml_usize_attr(open_tag, "errors", path)?;
                declared_testsuites_failures =
                    declared_testsuites_failures.saturating_add(f_cnt.saturating_add(e_cnt));
                if !open_tag.ends_with("/>") {
                    open_testsuites += 1;
                }
                pos = open_end + 1;
                continue;
            }
        }
        if xml[tag_start..].starts_with("<testsuite") {
            let after_kw = tag_start + "<testsuite".len();
            let next_b = xml.as_bytes().get(after_kw).copied().unwrap_or(0);
            if next_b.is_ascii_whitespace() || next_b == b'>' || next_b == b'/' {
                let open_end = find_xml_tag_end(&xml, tag_start)
                    .ok_or_else(|| format!("Unterminated <testsuite> tag in {}", path.display()))?;
                let open_tag = &xml[tag_start..=open_end];
                saw_suite_root = true;
                let f_cnt = parse_optional_xml_usize_attr(open_tag, "failures", path)?;
                let e_cnt = parse_optional_xml_usize_attr(open_tag, "errors", path)?;
                let suite_declared = f_cnt.saturating_add(e_cnt);
                if suite_stack.is_empty() {
                    declared_testsuite_failures_sum =
                        declared_testsuite_failures_sum.saturating_add(suite_declared);
                }
                if open_tag.ends_with("/>") {
                    if suite_declared > 0 {
                        return Err(format!(
                            "JUnit suite-level failures/errors ({suite_declared}) exceed testcase failures (0) in {}",
                            path.display()
                        ));
                    }
                } else {
                    suite_stack.push((suite_declared, 0));
                }
                pos = open_end + 1;
                continue;
            }
        }
        if !xml[tag_start..].starts_with("<testcase") {
            pos = tag_start + 1;
            continue;
        }
        let after_kw = tag_start + "<testcase".len();
        let next_b = xml.as_bytes().get(after_kw).copied().unwrap_or(0);
        if !(next_b.is_ascii_whitespace() || next_b == b'>' || next_b == b'/') {
            pos = after_kw;
            continue;
        }
        let open_end = find_xml_tag_end(&xml, tag_start)
            .ok_or_else(|| format!("Unterminated <testcase> tag in {}", path.display()))?;
        let open_tag = &xml[tag_start..=open_end];
        let self_closing = open_tag.ends_with("/>");
        let name = extract_xml_attr(open_tag, "name").unwrap_or_else(|| "unnamed".to_string());
        total += 1;

        if self_closing {
            pos = open_end + 1;
        } else {
            let (close_start, close_end) =
                find_close_tag_skipping_special(&xml, open_end + 1, "testcase", path)?
                    .ok_or_else(|| format!("Missing </testcase> in {}", path.display()))?;
            let body = &xml[open_end + 1..close_start];
            if has_child_tag(body, "failure") || has_child_tag(body, "error") {
                failed_names.push(name);
                if let Some(cur_suite) = suite_stack.last_mut() {
                    cur_suite.1 = cur_suite.1.saturating_add(1);
                }
            }
            pos = close_end;
        }
    }

    if !saw_suite_root {
        return Err(format!(
            "Missing <testsuite> or <testsuites> root element in {}",
            path.display()
        ));
    }
    if open_testsuites != 0 || !suite_stack.is_empty() {
        return Err(format!(
            "Truncated JUnit XML in {}: unclosed <testsuite>/<testsuites> element",
            path.display()
        ));
    }
    let total_declared = declared_testsuites_failures.max(declared_testsuite_failures_sum);
    if total_declared > failed_names.len() {
        return Err(format!(
            "JUnit suite-level failures/errors ({total_declared}) exceed testcase failures ({}) in {}",
            failed_names.len(),
            path.display()
        ));
    }

    Ok(JUnitSummary {
        total,
        failed_names,
    })
}

fn parse_optional_xml_usize_attr(tag: &str, attr: &str, path: &Path) -> Result<usize, String> {
    match extract_xml_attr(tag, attr) {
        None => Ok(0),
        Some(raw) => raw.trim().parse::<usize>().map_err(|e| {
            format!(
                "Invalid JUnit attribute `{attr}`='{raw}' in {}: {e}",
                path.display()
            )
        }),
    }
}

fn has_child_tag(body: &str, tag: &str) -> bool {
    let pat = format!("<{tag}");
    let mut pos = 0;
    while let Some(rel) = body[pos..].find('<') {
        let lt = pos + rel;
        if body[lt..].starts_with("<![CDATA[") {
            match body[lt + 9..].find("]]>") {
                Some(end) => pos = lt + 9 + end + 3,
                None => return false,
            }
        } else if body[lt..].starts_with("<!--") {
            match body[lt + 4..].find("-->") {
                Some(end) => pos = lt + 4 + end + 3,
                None => return false,
            }
        } else if body[lt..].starts_with("<?") {
            match body[lt + 2..].find("?>") {
                Some(end) => pos = lt + 2 + end + 2,
                None => return false,
            }
        } else if body[lt..].starts_with(&pat) {
            let after = lt + pat.len();
            let next_b = body.as_bytes().get(after).copied().unwrap_or(0);
            if next_b.is_ascii_whitespace() || next_b == b'>' || next_b == b'/' {
                return true;
            }
            pos = after;
        } else {
            pos = lt + 1;
        }
    }
    false
}

fn decode_xml_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else if let Some((ch, tail)) = decode_xml_numeric_char_ref(after) {
            out.push(ch);
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn decode_xml_numeric_char_ref(after: &str) -> Option<(char, &str)> {
    let body = after.strip_prefix("&#")?;
    let semi = body.find(';')?;
    let digits = &body[..semi];
    let tail = &body[semi + 1..];
    let code = if let Some(hex) = digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(hex, 16).ok()?
    } else {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        digits.parse::<u32>().ok()?
    };
    let ch = char::from_u32(code)?;
    Some((ch, tail))
}

fn extract_xml_attr(tag: &str, attr: &str) -> Option<String> {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    if i < len && bytes[i] == b'<' {
        i += 1;
        while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
            i += 1;
        }
    }

    while i < len {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }

        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name_end = i;
        if name_start == name_end {
            i += 1;
            continue;
        }
        let key = &tag[name_start..name_end];

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            continue;
        }
        i += 1;

        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        let q = bytes[i];
        if q == b'"' || q == b'\'' {
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != q {
                i += 1;
            }
            if i < len && bytes[i] == q {
                let val_end = i;
                i += 1;
                if key == attr {
                    return Some(decode_xml_entities(&tag[val_start..val_end]));
                }
            } else {
                break;
            }
        } else {
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/'
            {
                i += 1;
            }
        }
    }
    None
}

pub fn verify_junit_report(
    path: &Path,
    allow_gui_audit_failure: bool,
) -> Result<JUnitSummary, String> {
    let summary = parse_junit_xml(path)?;
    let ok = summary.total > 0
        && (summary.failed_names.is_empty()
            || (allow_gui_audit_failure
                && summary
                    .failed_names
                    .iter()
                    .all(|name| name == "test_gui_audit" || name.starts_with("test_gui_audit_"))));
    if !ok {
        return Err(format!(
            "Missing or failing test results: {}",
            path.display()
        ));
    }
    Ok(summary)
}

fn discover_sysfs_keyboard(sysfs_leds: &Path) -> Result<(Value, i64), String> {
    let mut nodes: Vec<(i64, PathBuf)> = Vec::new();
    let entries = fs::read_dir(sysfs_leds)
        .map_err(|e| format!("Failed to inspect {}: {e}", sysfs_leds.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed reading led entry: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let id = if name == "rgb:kbd_backlight" {
            Some(0_i64)
        } else if let Some(suffix) = name.strip_prefix("rgb:kbd_backlight_") {
            suffix
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0 && suffix.bytes().all(|b| b.is_ascii_digit()))
        } else {
            None
        };
        if let Some(led_id) = id {
            let path = entry.path();
            if fs::symlink_metadata(path.join("multi_intensity"))
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
            {
                nodes.push((led_id, path));
            }
        }
    }
    nodes.sort_by_key(|(id, _)| *id);
    let unique: BTreeSet<i64> = nodes.iter().map(|(id, _)| *id).collect();
    if nodes.is_empty() || unique.len() != nodes.len() {
        return Err("Cannot identify physical RGB keyboard LEDs".to_string());
    }

    const MAX_SYSFS_ATTR_BYTES: u64 = 64 * 1024;
    let read_sysfs_attr = |attr_path: &Path| -> Result<String, io::Error> {
        let (file, _) = crate::open_regular_file_nofollow(attr_path)?;
        let mut buf = String::new();
        io::Read::read_to_string(
            &mut io::Read::take(file, MAX_SYSFS_ATTR_BYTES + 1),
            &mut buf,
        )?;
        if buf.len() as u64 > MAX_SYSFS_ATTR_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("sysfs attribute exceeds {MAX_SYSFS_ATTR_BYTES}-byte limit"),
            ));
        }
        Ok(buf)
    };

    let mut maxima = BTreeSet::new();
    for (_, path) in &nodes {
        let max_text = read_sysfs_attr(&path.join("max_brightness"))
            .map_err(|e| format!("Failed reading max_brightness in {}: {e}", path.display()))?;
        let max_val = max_text
            .trim()
            .parse::<i64>()
            .map_err(|_| format!("Invalid max_brightness in {}", path.display()))?;
        if max_val <= 0 {
            return Err(format!(
                "Invalid max_brightness ({max_val}) in {}: expected > 0",
                path.display()
            ));
        }
        maxima.insert(max_val);
    }
    if maxima.len() != 1 {
        return Err("Inconsistent keyboard brightness limits".to_string());
    }
    let max_brightness = *maxima.iter().next().unwrap();

    let bright_text = read_sysfs_attr(&nodes[0].1.join("brightness"))
        .map_err(|e| format!("Failed reading brightness in {}: {e}", nodes[0].1.display()))?;
    let brightness = bright_text
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("Invalid brightness in {}", nodes[0].1.display()))?;
    if !(0..=max_brightness).contains(&brightness) {
        return Err(format!(
            "Invalid brightness ({brightness}) in {}: expected 0..={max_brightness}",
            nodes[0].1.display()
        ));
    }

    let led_ids: Vec<i64> = nodes.iter().map(|(id, _)| *id).collect();
    let capabilities = json!({
        "zones": nodes.len(),
        "maxBrightness": max_brightness,
        "ledIds": led_ids,
    });
    Ok((capabilities, brightness))
}

fn dir_files_total_size(root: &Path) -> Result<u64, String> {
    dir_files_total_size_inner(root, 0)
}

fn dir_files_total_size_inner(root: &Path, depth: usize) -> Result<u64, String> {
    if depth > MAX_COPY_DIR_DEPTH {
        return Err(format!(
            "Refusing to traverse staged directory beyond depth {MAX_COPY_DIR_DEPTH}: {}",
            root.display()
        ));
    }
    let mut total = 0_u64;
    let entries = fs::read_dir(root)
        .map_err(|e| format!("Failed reading staged dir {}: {e}", root.display()))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("Failed reading staged entry in {}: {e}", root.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("Failed inspecting staged {}: {e}", path.display()))?;
        if meta.is_dir() {
            total = total.saturating_add(dir_files_total_size_inner(&path, depth + 1)?);
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    Ok(total)
}

fn parse_cmake_version(cmake_lists: &str) -> Result<String, String> {
    let info = crate::scan_cmake_version(cmake_lists)
        .map_err(|_| "Could not determine VERSION in CMakeLists.txt".to_string())?;
    if info.base.is_empty() || !info.base.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return Err(format!("Invalid VERSION '{}' in CMakeLists.txt", info.base));
    }
    Ok(match info.prerelease {
        Some(pre) => {
            let pre_sanitized: String = pre.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            if pre_sanitized.is_empty() {
                info.base
            } else {
                format!("{}{pre_sanitized}", info.base)
            }
        }
        None => info.base,
    })
}

pub fn prepare_deployment(
    args: &PrepareDeploymentArgs,
    repo_root: &Path,
    runner: &dyn CommandRunner,
    allow_root_for_tests: bool,
) -> Result<Value, String> {
    if !allow_root_for_tests && current_euid_is_root() {
        return Err("Prepare the bundle as the desktop user".to_string());
    }

    let normal_tests_path = fs::canonicalize(&args.normal_tests).map_err(|e| {
        format!(
            "Failed resolving normal-tests path {}: {e}",
            args.normal_tests.display()
        )
    })?;
    let preview_tests_path = fs::canonicalize(&args.preview_tests).map_err(|e| {
        format!(
            "Failed resolving preview-tests path {}: {e}",
            args.preview_tests.display()
        )
    })?;
    let build_dir = fs::canonicalize(&args.build_dir).map_err(|e| {
        format!(
            "Failed resolving build-dir path {}: {e}",
            args.build_dir.display()
        )
    })?;
    let normal_summary = verify_junit_report(&normal_tests_path, args.allow_gui_audit_failure)?;
    let preview_summary = verify_junit_report(&preview_tests_path, args.allow_gui_audit_failure)?;

    let cache_text = crate::read_regular_to_string_nofollow(&build_dir.join("CMakeCache.txt"))
        .map_err(|e| format!("Failed reading CMakeCache.txt: {e}"))?;
    let cache_lines: Vec<&str> = cache_text.lines().collect();
    for required in [
        "UCC_READ_ONLY_PREVIEW:BOOL=OFF",
        "CMAKE_INSTALL_PREFIX:PATH=/usr",
        "BUILD_GUI:BOOL=ON",
        "UCC_PACKAGE_RUST_RUNTIME:BOOL=ON",
    ] {
        if !cache_lines.contains(&required) {
            return Err(format!("Unsuitable installation build: {required}"));
        }
    }

    let (capabilities, brightness) = discover_sysfs_keyboard(&args.sysfs_leds)?;

    create_private_dir(&args.output_dir, "Failed creating private bundle dir")?;
    let stage_result: Result<Value, String> = (|| {
        let bundle = fs::canonicalize(&args.output_dir)
            .map_err(|e| format!("Failed resolving bundle path: {e}"))?;

        write_private_file(
            &bundle.join("capabilities.json"),
            &(serde_json::to_string_pretty(&capabilities).unwrap() + "\n"),
            0o600,
        )?;

        let snapshot = bundle.join("source");
        create_private_dir(&snapshot, "mkdir source failed")?;

        let data_origins: Vec<PathBuf> = ["config", "keyboard_colors", "lightbar", "gui_settings"]
            .into_iter()
            .map(|k| args.data_dir.join(format!("{k}.json")))
            .collect();
        let tcc_origins = [args.tcc_dir.join("settings"), args.tcc_dir.join("profiles")];

        let snap_data = snapshot.join("Data");
        create_private_dir(&snap_data, "mkdir Data failed")?;

        let snap_tcc = snapshot.join("tcc");
        create_private_dir(&snap_tcc, "mkdir tcc failed")?;

        let snap_asar = snapshot.join("app.asar");

        let mut fingerprints = Vec::new();
        let mut copy_and_fingerprint = |origin: &Path, snap_dst: &Path| -> Result<(), String> {
            let resolved = fs::canonicalize(origin)
                .map_err(|e| format!("Failed resolving {}: {e}", origin.display()))?;
            let digest = copy_private_regular_file_with_sha256(&resolved, snap_dst)?;
            fingerprints.push(json!({
                "path": resolved.display().to_string(),
                "sha256": digest,
            }));
            Ok(())
        };
        for origin in &data_origins {
            copy_and_fingerprint(origin, &snap_data.join(origin.file_name().unwrap()))?;
        }
        for origin in &tcc_origins {
            copy_and_fingerprint(origin, &snap_tcc.join(origin.file_name().unwrap()))?;
        }
        copy_and_fingerprint(&args.tcc_archive, &snap_asar)?;

        let import_dir = bundle.join("import");
        let report = run_import_offline(&ImportOfflineArgs {
            data_dir: snap_data,
            output_dir: import_dir.clone(),
            capabilities: bundle.join("capabilities.json"),
            settings: None,
            tcc_dir: Some(snap_tcc),
            tcc_archive: Some(snap_asar),
            brightness: Some(brightness),
        })?;
        write_private_file(
            &bundle.join("migration.log"),
            &(serde_json::to_string_pretty(&report).unwrap() + "\n"),
            0o600,
        )?;

        if report
            .get("unresolvedProfiles")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
        {
            return Err("Some original profiles remain unresolved".to_string());
        }

        let rust_target_dir = crate::resolve_cargo_target_dir(repo_root)?;
        let rust_release_dir = rust_target_dir.join("release");
        let cpp_import_check = build_dir.join("bin/ucc-import-check");
        let import_check_bin = if cpp_import_check.is_file() {
            cpp_import_check
        } else if rust_release_dir.join("ucc-import-check").is_file() {
            rust_release_dir.join("ucc-import-check")
        } else if rust_target_dir.join("debug/ucc-import-check").is_file() {
            rust_target_dir.join("debug/ucc-import-check")
        } else {
            rust_release_dir.join("ucc-import-check")
        };
        let import_check_str = import_check_bin.display().to_string();
        let import_settings_str = import_dir.join("settings").display().to_string();
        let caps_path_str = bundle.join("capabilities.json").display().to_string();
        run_checked(
            runner,
            &import_check_str,
            &[&import_settings_str, &caps_path_str],
            &[],
        )?;

        let stage = bundle.join("stage");
        let build_str = build_dir.display().to_string();
        let stage_str = stage.display().to_string();
        let install_out = run_checked(
            runner,
            "cmake",
            &["--install", &build_str],
            &[("DESTDIR", &stage_str)],
        )?;
        let xtask_exe = std::env::current_exe()
            .map_err(|e| format!("Failed resolving current xtask executable: {e}"))?;
        let xtask_exe_str = xtask_exe.display().to_string();
        let stage_usr_str = stage.join("usr").display().to_string();
        let rust_bin_str = rust_release_dir.display().to_string();
        let runtime_out = run_checked(
            runner,
            &xtask_exe_str,
            &["install-runtime", "--", &stage_usr_str, &rust_bin_str],
            &[],
        )?;
        write_private_file(
            &bundle.join("install.log"),
            &format!(
                "{}{}{}{}",
                install_out.stdout, install_out.stderr, runtime_out.stdout, runtime_out.stderr
            ),
            0o600,
        )?;

        let etc_ucc = stage.join("etc/ucc");
        fs::create_dir_all(&etc_ucc).map_err(|e| format!("mkdir etc/ucc failed: {e}"))?;
        set_path_mode(&stage.join("etc"), 0o755)?;
        set_path_mode(&etc_ucc, 0o755)?;
        let staged_settings = etc_ucc.join("settings");
        copy_private_regular_file(&import_dir.join("settings"), &staged_settings)
            .map_err(|e| format!("Copy settings failed: {e}"))?;

        let repo_str = repo_root.display().to_string();
        let commit = run_checked(runner, "git", &["-C", &repo_str, "rev-parse", "HEAD"], &[])?
            .stdout
            .trim()
            .to_string();
        let revision = run_checked(
            runner,
            "git",
            &["-C", &repo_str, "rev-list", "--count", "HEAD"],
            &[],
        )?
        .stdout
        .trim()
        .to_string();
        let cmake_lists = crate::read_regular_to_string_nofollow(&repo_root.join("CMakeLists.txt"))
            .map_err(|e| format!("Failed reading CMakeLists.txt: {e}"))?;
        let base_version = parse_cmake_version(&cmake_lists)?;
        let commit_prefix: String = commit.chars().take(8).collect();
        let pkgbuild_content = crate::read_regular_to_string_nofollow(&repo_root.join("PKGBUILD"))
            .map_err(|e| format!("Failed reading PKGBUILD: {e}"))?;
        let epoch = parse_pkgbuild_epoch(&pkgbuild_content)?;
        let version = format!("{base_version}.r{revision}.g{commit_prefix}-1");
        let epoch_prefix = if epoch == "0" {
            String::new()
        } else {
            format!("{epoch}:")
        };
        let full_pkgver = format!("{epoch_prefix}{version}");

        let mut metadata = vec![
            format!("pkgname = {PACKAGE_NAME}"),
            format!("pkgbase = {PACKAGE_NAME}"),
            format!("pkgver = {full_pkgver}"),
            "pkgdesc = ucc-rusted system control center for Uniwill/Clevo/TUXEDO laptops"
                .to_string(),
            format!("builddate = {}", unix_secs_now()),
            "packager = Local ucc-rusted build".to_string(),
            format!("size = {}", dir_files_total_size(&stage)?),
            "arch = x86_64".to_string(),
            "license = GPL-3.0-or-later".to_string(),
            "backup = etc/ucc/settings".to_string(),
        ];
        for autostart_rel in [
            "etc/xdg/autostart/ucc-desktop-tray.desktop",
            "etc/xdg/autostart/ucc-session-agent.desktop",
        ] {
            if stage.join(autostart_rel).is_file() {
                metadata.push(format!("backup = {autostart_rel}"));
            }
        }
        metadata.extend([
            format!("provides = uniwill-control-center={epoch_prefix}{base_version}"),
            format!("provides = frixit-control-center={epoch_prefix}{base_version}"),
            "conflict = uniwill-control-center".to_string(),
            "conflict = uniwill-control-center-mechrevo".to_string(),
            "conflict = frixit-control-center".to_string(),
            "replaces = frixit-control-center".to_string(),
        ]);
        for dep in [
            "qt6-base",
            "qt6-charts",
            "qt6-svg",
            "systemd-libs",
            "dbus",
            "polkit",
            "hicolor-icon-theme",
            "libxcb",
        ] {
            metadata.push(format!("depend = {dep}"));
        }
        write_private_file(
            &stage.join(".PKGINFO"),
            &(metadata.join("\n") + "\n"),
            0o644,
        )?;
        let install_script = repo_root.join("ucc.install");
        match fs::symlink_metadata(&install_script) {
            Ok(_) => {
                let install_content = crate::read_regular_to_string_nofollow(&install_script)
                    .map_err(|e| format!("Failed reading {}: {e}", install_script.display()))?;
                write_private_file(&stage.join(".INSTALL"), &install_content, 0o644)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!("Failed stat {}: {e}", install_script.display()));
            }
        }

        let package_name = format!("{PACKAGE_NAME}-{version}-x86_64.pkg.tar.zst");
        let package_path = bundle.join(&package_name);
        let package_str = package_path.display().to_string();
        let mut entries: Vec<String> = fs::read_dir(&stage)
            .map_err(|e| format!("Failed reading stage dir: {e}"))?
            .map(|res| {
                res.map(|e| e.file_name().to_string_lossy().into_owned())
                    .map_err(|e| format!("Stage dir entry error: {e}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();

        let mut tar_args: Vec<String> = vec![
            "--create",
            "--zstd",
            "--uid",
            "0",
            "--gid",
            "0",
            "--uname",
            "root",
            "--gname",
            "root",
            "--file",
            &package_str,
            "-C",
            &stage_str,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        tar_args.push("--".to_string());
        tar_args.extend(entries);
        let tar_res = runner.run("bsdtar", &tar_args)?;
        if tar_res.status != 0 {
            return Err(format!("bsdtar failed: {}", tar_res.stderr));
        }
        set_path_mode(&package_path, 0o600)?;

        let qip = run_checked(runner, "pacman", &["-Qip", &package_str], &[])?;
        write_private_file(&bundle.join("package-info.txt"), &qip.stdout, 0o600)?;

        copy_private_regular_file(&normal_tests_path, &bundle.join("normal-tests.xml"))
            .map_err(|e| format!("Copy normal-tests.xml failed: {e}"))?;
        copy_private_regular_file(&preview_tests_path, &bundle.join("preview-tests.xml"))
            .map_err(|e| format!("Copy preview-tests.xml failed: {e}"))?;

        let manifest = json!({
            "commit": commit,
            "version": full_pkgver,
            "package": package_name,
            "packageSha256": file_sha256(&package_path)?,
            "capabilitiesSha256": file_sha256(&bundle.join("capabilities.json"))?,
            "inputs": fingerprints,
            "tests": {
                "normal": normal_summary.total,
                "preview": preview_summary.total,
            },
            "migration": report,
            "testFailures": {
                "normal": normal_summary.failed_names,
                "preview": preview_summary.failed_names,
            },
            "guiAuditFailureAcceptedForLaunch": args.allow_gui_audit_failure,
        });
        write_private_file(
            &bundle.join("deployment.json"),
            &(serde_json::to_string_pretty(&manifest).unwrap() + "\n"),
            0o600,
        )?;

        Ok(json!({
            "bundle": bundle.display().to_string(),
            "package": package_name,
            "tests": [normal_summary.total, preview_summary.total],
        }))
    })();
    if let Err(err) = stage_result {
        let _ = fs::remove_dir_all(&args.output_dir);
        return Err(err);
    }
    stage_result
}

// ---------------------------------------------------------------------------
// 3. System deploy & rollback (`maintenance deploy`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnitSnapshot {
    pub active: String,
    pub enabled: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentState {
    pub phase: String,
    pub package: String,
    pub manifest: Value,
    pub package_installed: bool,
    pub package_install_started: bool,
    pub services_touched: bool,
    pub units: BTreeMap<String, UnitSnapshot>,
}

fn parse_pkgbuild_epoch(pkgbuild: &str) -> Result<String, String> {
    let mut found: Option<String> = None;
    crate::release::for_each_top_level_bash_assignment(pkgbuild, |_idx, line, start, end| {
        let tok = &line[start..end];
        if tok.starts_with("epoch+=") || tok.starts_with("epoch[") {
            return Err(format!(
                "Unsupported epoch assignment in PKGBUILD (expected plain epoch=<non-negative integer>): {line}"
            ));
        }
        if let Some(rest) = tok.strip_prefix("epoch=") {
            let unquoted = if rest.starts_with('"') {
                rest.strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .ok_or_else(|| {
                        format!("Unterminated double-quoted epoch= in PKGBUILD: {line}")
                    })?
            } else if rest.starts_with('\'') {
                rest.strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .ok_or_else(|| {
                        format!("Unterminated single-quoted epoch= in PKGBUILD: {line}")
                    })?
            } else {
                rest
            };
            if unquoted.is_empty() || !unquoted.chars().all(|c| c.is_ascii_digit()) {
                return Err(format!(
                    "Invalid epoch= in PKGBUILD (expected non-negative integer): {line}"
                ));
            }
            let epoch: u64 = unquoted.parse().map_err(|_| {
                format!("Invalid epoch= in PKGBUILD (expected non-negative integer): {line}")
            })?;
            found = Some(epoch.to_string());
        }
        Ok(())
    })?;
    crate::release::validate_bash_syntax(pkgbuild, "PKGBUILD")?;
    Ok(found.unwrap_or_else(|| "0".to_string()))
}

fn sanitize_root_relative_path(abs_path: &str) -> Result<PathBuf, String> {
    if abs_path.is_empty() || abs_path.contains('\0') {
        return Err(format!("Invalid deployment path: {abs_path:?}"));
    }
    let stripped = abs_path.trim_start_matches('/');
    let mut rel = PathBuf::new();
    for comp in Path::new(stripped).components() {
        match comp {
            Component::Normal(seg) => rel.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Path traversal or invalid component rejected in deployment path: {abs_path}"
                ));
            }
        }
    }
    if rel.as_os_str().is_empty() {
        return Err(format!("Empty relative deployment path: {abs_path:?}"));
    }
    Ok(rel)
}

/// Manages staged package installation, post-install verification, and atomic rollback.
pub struct DeploymentManager<'a> {
    pub bundle: PathBuf,
    pub root: PathBuf,
    pub runner: &'a dyn CommandRunner,
    pub backup: Option<PathBuf>,
    pub state: Option<DeploymentState>,
}

impl<'a> DeploymentManager<'a> {
    pub fn new(bundle: &Path, root: &Path, runner: &'a dyn CommandRunner) -> Self {
        Self {
            bundle: fs::canonicalize(bundle).unwrap_or_else(|_| bundle.to_path_buf()),
            root: root.to_path_buf(),
            runner,
            backup: None,
            state: None,
        }
    }

    pub fn from_backup(
        backup: &Path,
        root: &Path,
        runner: &'a dyn CommandRunner,
    ) -> Result<Self, String> {
        let probe = Self {
            bundle: backup.to_path_buf(),
            root: root.to_path_buf(),
            runner,
            backup: None,
            state: None,
        };
        let deployments_dir = probe.path("/var/lib/ucc/deployments")?;
        let canonical_deployments = fs::canonicalize(&deployments_dir).map_err(|e| {
            format!(
                "Failed resolving deployments directory {}: {e}",
                deployments_dir.display()
            )
        })?;
        let canonical_backup = fs::canonicalize(backup)
            .map_err(|e| format!("Failed resolving backup {}: {e}", backup.display()))?;
        if canonical_backup.parent() != Some(canonical_deployments.as_path()) {
            return Err(format!(
                "Refusing backup outside {}: {}",
                canonical_deployments.display(),
                canonical_backup.display()
            ));
        }
        let backup_meta = fs::symlink_metadata(&canonical_backup).map_err(|e| {
            format!(
                "Failed inspecting backup {}: {e}",
                canonical_backup.display()
            )
        })?;
        if !backup_meta.is_dir() {
            return Err(format!(
                "Backup path is not a directory: {}",
                canonical_backup.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let canonical_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            if canonical_root == Path::new("/") {
                if let Some(parent_dir) = canonical_deployments.parent() {
                    let parent_meta = fs::symlink_metadata(parent_dir).map_err(|e| {
                        format!(
                            "Failed inspecting deployments parent directory {}: {e}",
                            parent_dir.display()
                        )
                    })?;
                    check_trusted_root_dir_meta(
                        parent_dir,
                        parent_meta.uid(),
                        parent_meta.permissions().mode(),
                    )?;
                }
                let deployments_meta =
                    fs::symlink_metadata(&canonical_deployments).map_err(|e| {
                        format!(
                            "Failed inspecting deployments directory {}: {e}",
                            canonical_deployments.display()
                        )
                    })?;
                check_private_root_dir_meta(
                    &canonical_deployments,
                    deployments_meta.uid(),
                    deployments_meta.permissions().mode(),
                )?;
                check_trusted_root_dir_meta(
                    &canonical_backup,
                    backup_meta.uid(),
                    backup_meta.permissions().mode(),
                )?;
            }
        }
        let state: DeploymentState = read_regular_json(
            &canonical_backup.join("state.json"),
            "reading backup state.json",
        )?;
        if state.phase == "rolled-back" {
            return Err("This deployment was already rolled back".to_string());
        }
        Ok(Self {
            bundle: canonical_backup.clone(),
            root: root.to_path_buf(),
            runner,
            backup: Some(canonical_backup),
            state: Some(state),
        })
    }

    fn sanitize_root_relative_path(abs_path: &str) -> Result<PathBuf, String> {
        sanitize_root_relative_path(abs_path)
    }

    fn path(&self, abs_path: &str) -> Result<PathBuf, String> {
        let rel = Self::sanitize_root_relative_path(abs_path)?;
        let canonical_root = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let mut cur = canonical_root.clone();
        for comp in rel.components() {
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Refusing to follow symlink in deployment path: {abs_path} ({})",
                            cur.display()
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!("Failed inspecting path {}: {err}", cur.display()));
                }
            }
        }
        if cur.exists() {
            let canonical_target = fs::canonicalize(&cur)
                .map_err(|e| format!("Failed resolving path {}: {e}", cur.display()))?;
            if !canonical_target.starts_with(&canonical_root) {
                return Err(format!(
                    "Deployment path escapes root {}: {abs_path}",
                    canonical_root.display()
                ));
            }
        }
        Ok(cur)
    }

    fn save(&self) -> Result<(), String> {
        let backup = self.backup.as_ref().ok_or("Missing backup path")?;
        let state = self.state.as_ref().ok_or("Missing deployment state")?;
        let target = backup.join("state.json");
        let content = serde_json::to_string_pretty(state)
            .map_err(|e| format!("Failed serializing deployment state: {e}"))?
            + "\n";
        write_private_file(&target, &content, 0o600)
    }

    fn verify_bundle_preflight(&self) -> Result<(Value, PathBuf, String, String), String> {
        let manifest: Value = read_regular_json(
            &self.bundle.join("deployment.json"),
            "reading deployment.json",
        )?;
        let name = manifest
            .get("package")
            .and_then(Value::as_str)
            .ok_or("Missing package name in deployment.json")?;
        if Path::new(name).file_name().and_then(|s| s.to_str()) != Some(name)
            || !name.starts_with(&format!("{PACKAGE_NAME}-"))
        {
            return Err("Invalid package filename".to_string());
        }
        let package = self.bundle.join(name);
        let meta = fs::symlink_metadata(&package)
            .map_err(|e| format!("Missing package {}: {e}", package.display()))?;
        let is_hex64 = |digest: &str| {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        };
        let expected_sha = manifest
            .get("packageSha256")
            .and_then(Value::as_str)
            .ok_or("Missing packageSha256 in deployment.json")?
            .to_string();
        if !is_hex64(&expected_sha) {
            return Err("Invalid packageSha256 in deployment.json".to_string());
        }
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Package checksum mismatch".to_string());
        }

        let expected_caps_sha = manifest
            .get("capabilitiesSha256")
            .and_then(Value::as_str)
            .ok_or("Missing capabilitiesSha256 in deployment.json")?
            .to_string();
        if !is_hex64(&expected_caps_sha) {
            return Err("Invalid capabilitiesSha256 in deployment.json".to_string());
        }
        let caps_path = self.bundle.join("capabilities.json");
        let caps_meta = fs::symlink_metadata(&caps_path)
            .map_err(|e| format!("Missing capabilities.json {}: {e}", caps_path.display()))?;
        if caps_meta.file_type().is_symlink() || !caps_meta.is_file() {
            return Err(format!(
                "Refusing symlink or non-regular capabilities.json: {}",
                caps_path.display()
            ));
        }

        let inputs = manifest
            .get("inputs")
            .and_then(Value::as_array)
            .ok_or("Missing inputs array in deployment.json")?;
        for item in inputs {
            let path_str = item
                .get("path")
                .and_then(Value::as_str)
                .ok_or("Missing input path")?;
            let expected_input_sha = item
                .get("sha256")
                .and_then(Value::as_str)
                .ok_or("Missing input sha256")?;
            if !is_hex64(expected_input_sha) {
                return Err(format!("Invalid input sha256 for {path_str}"));
            }
            let resolved_input = self.path(path_str)?;
            let input_meta = fs::symlink_metadata(&resolved_input)
                .map_err(|e| format!("Missing source configuration {path_str}: {e}"))?;
            if input_meta.file_type().is_symlink() || !input_meta.is_file() {
                return Err(format!(
                    "Refusing symlink or non-regular input file: {path_str}"
                ));
            }
        }

        Ok((manifest, package, expected_sha, expected_caps_sha))
    }

    fn verify_host_clean_for_first_install(&self) -> Result<(), String> {
        if run_unchecked(self.runner, "pacman", &["-Q", PACKAGE_NAME])?.status == 0 {
            return Err(
                "This first-install tool refuses to overwrite an installed UCC package".to_string(),
            );
        }
        if self.path("/usr/bin/uccd")?.exists() || self.path("/etc/ucc/settings")?.exists() {
            return Err(
                "Existing unmanaged UCC installation requires a separate upgrade migration"
                    .to_string(),
            );
        }
        Ok(())
    }

    pub fn verify_bundle(&self) -> Result<(Value, PathBuf), String> {
        let (manifest, package, expected_sha, expected_caps_sha) =
            self.verify_bundle_preflight()?;
        if file_sha256(&package)? != expected_sha {
            return Err("Package checksum mismatch".to_string());
        }
        if file_sha256(&self.bundle.join("capabilities.json"))? != expected_caps_sha {
            return Err("capabilities.json checksum mismatch".to_string());
        }
        if let Some(inputs) = manifest.get("inputs").and_then(Value::as_array) {
            for item in inputs {
                let path_str = item
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("Missing input path")?;
                let expected = item
                    .get("sha256")
                    .and_then(Value::as_str)
                    .ok_or("Missing input sha256")?;
                let resolved_input = self.path(path_str)?;
                if file_sha256(&resolved_input)? != expected {
                    return Err(format!("Source configuration changed: {path_str}"));
                }
            }
        }
        self.verify_host_clean_for_first_install()?;
        Ok((manifest, package))
    }

    pub fn install(&mut self) -> Result<PathBuf, String> {
        let (manifest, package, expected_pkg_sha, expected_caps_sha) =
            self.verify_bundle_preflight()?;
        let pkg_filename = package.file_name().ok_or("Invalid package filename")?;
        let stamp = format_utc_stamp(unix_secs_now());
        let short_hash: String = expected_pkg_sha.chars().take(8).collect();
        let deployments_root = self.path("/var/lib/ucc/deployments")?;
        ensure_deployments_root(&self.root, &deployments_root)?;
        let _deploy_lock = acquire_dir_lock(&deployments_root, "deployment")?;
        self.verify_host_clean_for_first_install()?;
        let base_name = format!("{stamp}-{short_hash}");
        let mut backup = None;
        for attempt in 0..64usize {
            let candidate = if attempt == 0 {
                deployments_root.join(&base_name)
            } else {
                deployments_root.join(format!("{base_name}-{attempt}"))
            };
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => {
                    set_path_mode(&candidate, 0o700)?;
                    backup = Some(candidate);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "Failed creating backup {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }
        let backup = backup.ok_or_else(|| {
            format!(
                "Failed creating unique backup directory under {} after 64 attempts for prefix {base_name}",
                deployments_root.display()
            )
        })?;

        let private_package = backup.join(pkg_filename);
        let private_caps = backup.join("capabilities.json");
        let stage_result: Result<(), String> = (|| {
            let copied_sha = copy_private_regular_file_with_sha256(&package, &private_package)?;
            if copied_sha != expected_pkg_sha {
                return Err("Package checksum mismatch".to_string());
            }
            let copied_caps_sha = copy_private_regular_file_with_sha256(
                &self.bundle.join("capabilities.json"),
                &private_caps,
            )
            .map_err(|e| format!("Failed staging capabilities.json: {e}"))?;
            if copied_caps_sha != expected_caps_sha {
                return Err("capabilities.json checksum mismatch".to_string());
            }

            for dir_abs in ["/etc/tcc", "/etc/ucc"] {
                let source = self.path(dir_abs)?;
                if source.is_dir() {
                    copy_dir_recursive(&source, &backup.join(dir_abs.trim_start_matches('/')))?;
                }
            }
            if let Some(inputs) = manifest.get("inputs").and_then(Value::as_array) {
                let backup_inputs_root = backup.join("inputs");
                create_private_dir(&backup_inputs_root, "mkdir backup inputs failed")?;
                let canonical_inputs_root = fs::canonicalize(&backup_inputs_root).map_err(|e| {
                    format!(
                        "Failed resolving backup inputs dir {}: {e}",
                        backup_inputs_root.display()
                    )
                })?;
                for item in inputs {
                    if let Some(p) = item.get("path").and_then(Value::as_str) {
                        let expected_sha = item
                            .get("sha256")
                            .and_then(Value::as_str)
                            .ok_or("Missing input sha256")?;
                        let rel = Self::sanitize_root_relative_path(p)?;
                        let src = self.path(p)?;
                        let dst = backup_inputs_root.join(&rel);
                        let mut cur = canonical_inputs_root.clone();
                        for comp in rel.components() {
                            cur.push(comp);
                            if let Ok(meta) = fs::symlink_metadata(&cur) {
                                if meta.file_type().is_symlink() {
                                    return Err(format!(
                                        "Refusing to write backup through symlink: {}",
                                        cur.display()
                                    ));
                                }
                            }
                        }
                        if let Some(parent) = dst.parent() {
                            fs::create_dir_all(parent)
                                .map_err(|e| format!("mkdir backup input failed: {e}"))?;
                            let canonical_parent = fs::canonicalize(parent).map_err(|e| {
                                format!("Failed resolving backup parent {}: {e}", parent.display())
                            })?;
                            if !canonical_parent.starts_with(&canonical_inputs_root) {
                                return Err(format!(
                                    "Backup input destination escapes backup/inputs: {p}"
                                ));
                            }
                        }
                        let actual_sha = copy_private_regular_file_with_sha256(&src, &dst)
                            .map_err(|e| {
                                format!("Backup copy failed for {}: {e}", src.display())
                            })?;
                        if actual_sha != expected_sha {
                            return Err(format!("Source configuration changed: {p}"));
                        }
                    }
                }
            }

            let mut units = BTreeMap::new();
            for unit in OLD_UNITS.iter().chain(NEW_UNITS.iter()) {
                let active = run_unchecked(self.runner, "systemctl", &["is-active", unit])?
                    .stdout
                    .trim()
                    .to_string();
                let enabled = run_unchecked(self.runner, "systemctl", &["is-enabled", unit])?
                    .stdout
                    .trim()
                    .to_string();
                units.insert((*unit).to_string(), UnitSnapshot { active, enabled });
            }

            self.backup = Some(backup.clone());
            self.state = Some(DeploymentState {
                phase: "prepared".to_string(),
                package: PACKAGE_NAME.to_string(),
                manifest: manifest.clone(),
                package_installed: false,
                package_install_started: false,
                services_touched: false,
                units,
            });
            self.save()
        })();

        if let Err(err) = stage_result {
            let _ = fs::remove_dir_all(&backup);
            self.backup = None;
            self.state = None;
            return Err(err);
        }

        let install_res = self.perform_install_steps(&private_package, &private_caps);
        if let Err(err) = install_res {
            if let Err(rb_err) = self.rollback_locked() {
                return Err(format!("{err}; ROLLBACK ERROR: {rb_err}"));
            }
            return Err(err);
        }

        Ok(backup)
    }

    fn perform_install_steps(&mut self, package: &Path, capabilities: &Path) -> Result<(), String> {
        let pkg_str = package.display().to_string();
        if let Some(state) = self.state.as_mut() {
            state.package_install_started = true;
        }
        self.save()?;

        run_checked(self.runner, "pacman", &["-U", "--noconfirm", &pkg_str], &[])?;
        if let Some(state) = self.state.as_mut() {
            state.package_installed = true;
        }
        self.save()?;

        let caps_str = capabilities.display().to_string();
        run_checked(
            self.runner,
            "/usr/lib/ucc/ucc-import-check",
            &["/etc/ucc/settings", &caps_str],
            &[],
        )?;
        run_checked(
            self.runner,
            "systemd-analyze",
            &["--man=no", "verify", "uccd.service", "uccd-sleep.service"],
            &[],
        )?;

        if let Some(state) = self.state.as_mut() {
            state.services_touched = true;
        }
        self.save()?;

        let present_old_units: Vec<&str> = OLD_UNITS
            .iter()
            .copied()
            .filter(|unit| {
                self.state
                    .as_ref()
                    .and_then(|st| st.units.get(*unit))
                    .is_none_or(|snap| {
                        snap.active == "active"
                            || (!snap.enabled.is_empty() && snap.enabled != "not-found")
                    })
            })
            .collect();
        // Stop the old sleep hook first: its ExecStop may start tccd.
        if present_old_units.contains(&OLD_UNITS[0]) {
            run_checked(self.runner, "systemctl", &["stop", OLD_UNITS[0]], &[])?;
        }
        let other_old: Vec<&str> = present_old_units
            .iter()
            .copied()
            .filter(|u| *u != OLD_UNITS[0])
            .collect();
        if !other_old.is_empty() {
            let mut stop_args = Vec::with_capacity(other_old.len() + 1);
            stop_args.push("stop");
            stop_args.extend(other_old.iter().copied());
            run_checked(self.runner, "systemctl", &stop_args, &[])?;
        }
        let mut persistent_old: Vec<&str> = Vec::new();
        let mut runtime_enabled_old: Vec<&str> = Vec::new();
        for unit in &present_old_units {
            if let Some(snap) = self.state.as_ref().and_then(|st| st.units.get(*unit)) {
                match snap.enabled.as_str() {
                    "enabled" => persistent_old.push(unit),
                    "enabled-runtime" => runtime_enabled_old.push(unit),
                    _ => {}
                }
            }
        }
        if !persistent_old.is_empty() {
            let mut disable_args = Vec::with_capacity(persistent_old.len() + 1);
            disable_args.push("disable");
            disable_args.extend(persistent_old.iter().copied());
            run_checked(self.runner, "systemctl", &disable_args, &[])?;
        }
        if !runtime_enabled_old.is_empty() {
            let mut disable_args = Vec::with_capacity(runtime_enabled_old.len() + 2);
            disable_args.push("disable");
            disable_args.push("--runtime");
            disable_args.extend(runtime_enabled_old.iter().copied());
            run_checked(self.runner, "systemctl", &disable_args, &[])?;
        }
        run_checked(
            self.runner,
            "systemctl",
            &["mask", "--runtime", "tccd.service", "tccd-sleep.service"],
            &[],
        )?;
        run_checked(self.runner, "systemctl", &["daemon-reload"], &[])?;
        run_checked(self.runner, "systemctl", &["reload", "dbus.service"], &[])?;
        run_checked(
            self.runner,
            "systemctl",
            &["enable", NEW_UNITS[0], NEW_UNITS[1]],
            &[],
        )?;
        run_checked(self.runner, "systemctl", &["start", "uccd.service"], &[])?;

        self.health()?;

        let prev_out = run_checked(self.runner, "ucc-cli", &["--json", "power", "status"], &[])?;
        let previous: Value = serde_json::from_str(&prev_out.stdout)
            .map_err(|e| format!("Invalid JSON from ucc-cli power status: {e}"))?;
        let prev_manual_mode = previous
            .get("manual_mode")
            .and_then(Value::as_str)
            .filter(|m| matches!(*m, "auto" | "ac" | "type_c" | "bat"))
            .ok_or_else(|| {
                format!(
                    "Invalid manual power mode before sleep: {:?}",
                    previous.get("manual_mode")
                )
            })?;
        run_checked(self.runner, "/usr/lib/ucc/ucc-sleep", &["prepare"], &[])?;
        run_checked(self.runner, "/usr/lib/ucc/ucc-sleep", &["resume"], &[])?;
        self.health()?;

        let res_out = run_checked(self.runner, "ucc-cli", &["--json", "power", "status"], &[])?;
        let resumed: Value = serde_json::from_str(&res_out.stdout)
            .map_err(|e| format!("Invalid JSON from ucc-cli power status after resume: {e}"))?;
        let resumed_manual_mode = resumed
            .get("manual_mode")
            .and_then(Value::as_str)
            .filter(|m| matches!(*m, "auto" | "ac" | "type_c" | "bat"))
            .ok_or_else(|| {
                format!(
                    "Invalid manual power mode after resume: {:?}",
                    resumed.get("manual_mode")
                )
            })?;
        if resumed_manual_mode != prev_manual_mode {
            return Err(format!(
                "Resume lifecycle did not preserve the manual power mode (before={prev_manual_mode}, after={resumed_manual_mode})"
            ));
        }

        if let Some(state) = self.state.as_mut() {
            state.phase = "installed".to_string();
        }
        self.save()?;
        Ok(())
    }

    pub fn health(&self) -> Result<(), String> {
        let supported = run_checked(
            self.runner,
            "busctl",
            &[
                "--timeout=15",
                "call",
                "com.uniwill.uccd",
                "/com/uniwill/uccd",
                "com.uniwill.uccd",
                "IsDeviceSupported",
            ],
            &[],
        )?;
        if supported.stdout.trim() != "b true" {
            return Err(format!(
                "UCC does not report a supported device: {}",
                supported.stdout.trim()
            ));
        }

        let policy_out = run_checked(self.runner, "ucc-cli", &["--json", "power", "status"], &[])?;
        let policy: Value = serde_json::from_str(&policy_out.stdout)
            .map_err(|e| format!("Invalid live power status JSON: {e}"))?;
        let mode = policy.get("current_mode").and_then(Value::as_str);
        if !matches!(mode, Some("ac" | "type_c" | "bat")) {
            return Err("Invalid live power policy".to_string());
        }

        run_checked(
            self.runner,
            "systemctl",
            &["is-active", "uccd.service"],
            &[],
        )?;
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<(), String> {
        let deployments_root = self.path("/var/lib/ucc/deployments")?;
        ensure_deployments_root(&self.root, &deployments_root)?;
        let _deploy_lock = acquire_dir_lock(&deployments_root, "deployment")?;
        if let Some(ref backup) = self.backup {
            let fresh: DeploymentState = read_regular_json(
                &backup.join("state.json"),
                "reloading backup state.json under lock",
            )?;
            self.state = Some(fresh);
        }
        self.rollback_locked()
    }

    fn rollback_locked(&mut self) -> Result<(), String> {
        let mut state = self.state.clone().ok_or("Missing deployment state")?;
        if state.phase == "rolled-back" {
            return Ok(());
        }
        let backup = self.backup.clone().ok_or("Missing backup path")?;

        if state.package_install_started && !state.package_installed {
            state.package_installed =
                run_unchecked(self.runner, "pacman", &["-Q", PACKAGE_NAME])?.status == 0;
            self.state = Some(state.clone());
            self.save()?;
        }

        if state.services_touched {
            let _ = run_unchecked(self.runner, "systemctl", &["stop", "uccd-sleep.service"]);
            let _ = run_unchecked(self.runner, "systemctl", &["stop", "uccd.service"]);
            let _ = run_unchecked(
                self.runner,
                "systemctl",
                &["disable", NEW_UNITS[0], NEW_UNITS[1]],
            );
        }

        if state.package_installed {
            if run_unchecked(self.runner, "pacman", &["-Q", PACKAGE_NAME])?.status == 0 {
                run_checked(
                    self.runner,
                    "pacman",
                    &["-R", "--noconfirm", PACKAGE_NAME],
                    &[],
                )?;
            }
            let settings_dir = self.path("/etc/ucc")?;
            let settings_dir_present = match fs::symlink_metadata(&settings_dir) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Refusing to retire symlink at /etc/ucc during rollback: {}",
                            settings_dir.display()
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(format!(
                            "Refusing to retire non-directory at /etc/ucc during rollback: {}",
                            settings_dir.display()
                        ));
                    }
                    true
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(format!(
                        "Failed inspecting /etc/ucc during rollback ({}): {e}",
                        settings_dir.display()
                    ));
                }
            };
            if settings_dir_present {
                let retired = backup.join("retired-ucc-settings");
                let retired_present = match fs::symlink_metadata(&retired) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return Err(format!(
                                "Refusing to use symlink at retired settings path during rollback: {}",
                                retired.display()
                            ));
                        }
                        if !meta.is_dir() {
                            return Err(format!(
                                "Refusing to use non-directory at retired settings path during rollback: {}",
                                retired.display()
                            ));
                        }
                        true
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(format!(
                            "Failed inspecting retired settings path during rollback ({}): {e}",
                            retired.display()
                        ));
                    }
                };
                if !retired_present {
                    if let Err(err) = fs::rename(&settings_dir, &retired) {
                        if err.kind() == io::ErrorKind::CrossesDevices
                            || err.raw_os_error() == Some(18)
                        {
                            let retired_tmp = create_unique_temp_dir(&retired)?;
                            if let Err(copy_err) = copy_dir_recursive(&settings_dir, &retired_tmp) {
                                let _ = fs::remove_dir_all(&retired_tmp);
                                return Err(copy_err);
                            }
                            fs::rename(&retired_tmp, &retired).map_err(|e| {
                                let _ = fs::remove_dir_all(&retired_tmp);
                                format!("Failed finalizing cross-device /etc/ucc backup: {e}")
                            })?;
                            crate::sync_parent_dir(&retired).map_err(|e| {
                                format!(
                                    "Failed syncing parent directory for {}: {e}",
                                    retired.display()
                                )
                            })?;
                            fs::remove_dir_all(&settings_dir).map_err(|e| {
                                format!("Failed removing /etc/ucc after cross-device copy: {e}")
                            })?;
                            crate::sync_parent_dir(&settings_dir).map_err(|e| {
                                format!(
                                    "Failed syncing parent directory for {}: {e}",
                                    settings_dir.display()
                                )
                            })?;
                        } else {
                            return Err(format!("Failed retiring /etc/ucc during rollback: {err}"));
                        }
                    } else {
                        crate::sync_parent_dir(&retired).map_err(|e| {
                            format!(
                                "Failed syncing parent directory for {}: {e}",
                                retired.display()
                            )
                        })?;
                        crate::sync_parent_dir(&settings_dir).map_err(|e| {
                            format!(
                                "Failed syncing parent directory for {}: {e}",
                                settings_dir.display()
                            )
                        })?;
                    }
                } else {
                    fs::remove_dir_all(&settings_dir)
                        .map_err(|e| format!("Failed removing /etc/ucc on rollback retry: {e}"))?;
                    crate::sync_parent_dir(&settings_dir).map_err(|e| {
                        format!(
                            "Failed syncing parent directory for {}: {e}",
                            settings_dir.display()
                        )
                    })?;
                }
            }
            let previous_etc = backup.join("etc");
            if let Ok(etc_meta) = fs::symlink_metadata(&previous_etc) {
                if etc_meta.file_type().is_symlink() {
                    return Err(format!(
                        "Refusing to follow symlink in backup restore path: {}",
                        previous_etc.display()
                    ));
                }
            }
            let previous = previous_etc.join("ucc");
            match fs::symlink_metadata(&previous) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Refusing to follow symlink in backup restore path: {}",
                            previous.display()
                        ));
                    }
                    if !meta.is_dir() {
                        return Err(format!(
                            "Backup restore path is not a directory: {}",
                            previous.display()
                        ));
                    }
                    let restore_tmp = create_unique_temp_dir(&settings_dir)?;
                    if let Err(copy_err) = copy_dir_recursive(&previous, &restore_tmp) {
                        let _ = fs::remove_dir_all(&restore_tmp);
                        return Err(copy_err);
                    }
                    if let Err(rename_err) = fs::rename(&restore_tmp, &settings_dir) {
                        let _ = fs::remove_dir_all(&restore_tmp);
                        return Err(format!(
                            "Failed atomically restoring {} from {}: {rename_err}",
                            settings_dir.display(),
                            previous.display()
                        ));
                    }
                    crate::sync_parent_dir(&settings_dir).map_err(|e| {
                        format!(
                            "Failed syncing parent directory for {}: {e}",
                            settings_dir.display()
                        )
                    })?;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(format!(
                        "Failed inspecting backup restore path {}: {err}",
                        previous.display()
                    ));
                }
            }
            state.package_installed = false;
            self.state = Some(state.clone());
            self.save()?;
        }

        if state.services_touched {
            let to_unmask: Vec<&str> = ["tccd.service", "tccd-sleep.service"]
                .into_iter()
                .filter(|unit| {
                    state
                        .units
                        .get(*unit)
                        .is_none_or(|snap| snap.enabled != "masked-runtime")
                })
                .collect();
            if !to_unmask.is_empty() {
                let mut unmask_args = Vec::with_capacity(to_unmask.len() + 2);
                unmask_args.push("unmask");
                unmask_args.push("--runtime");
                unmask_args.extend(to_unmask);
                run_checked(self.runner, "systemctl", &unmask_args, &[])?;
            }
            run_checked(self.runner, "systemctl", &["daemon-reload"], &[])?;
            let _ = run_unchecked(self.runner, "systemctl", &["reload", "dbus.service"]);

            // Restore sleep hook before main daemon: sleep hook start may stop tccd.
            for unit in OLD_UNITS {
                if let Some(saved) = state.units.get(unit) {
                    match saved.enabled.as_str() {
                        "enabled" => {
                            run_checked(self.runner, "systemctl", &["enable", unit], &[])?;
                        }
                        "enabled-runtime" => {
                            run_checked(
                                self.runner,
                                "systemctl",
                                &["enable", "--runtime", unit],
                                &[],
                            )?;
                        }
                        _ => {}
                    }
                    if saved.active == "active" {
                        run_checked(self.runner, "systemctl", &["start", unit], &[])?;
                    }
                }
            }
        }

        state.phase = "rolled-back".to_string();
        self.state = Some(state);
        self.save()?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 4. Desktop transition (`maintenance desktop-transition`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopTransitionState {
    pub source: String,
    pub phase: String,
    pub files: BTreeMap<String, bool>,
    pub old_units: Vec<String>,
}

/// Installs packaged systemd user units into `<dest_usr>/lib/systemd/user/`.
pub fn install_user_systemd_units(
    repo_root: &Path,
    dest_usr: &Path,
) -> Result<Vec<PathBuf>, String> {
    let unit_dir = dest_usr.join("lib/systemd/user");
    fs::create_dir_all(&unit_dir)
        .map_err(|e| format!("Failed creating {}: {e}", unit_dir.display()))?;
    let mut installed = Vec::with_capacity(USER_SYSTEMD_UNITS.len());
    for (unit_name, rel_src) in USER_SYSTEMD_UNITS {
        let src = repo_root.join(rel_src);
        let content = crate::read_regular_to_string_nofollow(&src)
            .map_err(|e| format!("Failed reading user unit {}: {e}", src.display()))?;
        let dst = unit_dir.join(unit_name);
        write_private_file(&dst, &content, 0o644)?;
        installed.push(dst);
    }
    Ok(installed)
}

/// Reloads the user systemd manager and restarts active UCC desktop user units.
pub fn restart_user_units(runner: &dyn CommandRunner) -> Result<(), String> {
    run_checked(runner, "systemctl", &["--user", "daemon-reload"], &[])?;
    let mut args = vec!["--user", "try-restart"];
    args.extend(DESKTOP_ACTIVATE_UNITS);
    run_checked(runner, "systemctl", &args, &[])?;
    Ok(())
}

/// Handles user desktop session quiesce, activation (`ADR-01` on-demand GUI), and restore.
pub struct DesktopTransition<'a> {
    pub directory: PathBuf,
    pub home: PathBuf,
    pub runner: &'a dyn CommandRunner,
    pub poll_attempts: usize,
    pub poll_interval: Duration,
    pub user_unit_dir: Option<PathBuf>,
}

impl<'a> DesktopTransition<'a> {
    pub fn new(directory: &Path, home: &Path, runner: &'a dyn CommandRunner) -> Self {
        Self {
            directory: directory.to_path_buf(),
            home: home.to_path_buf(),
            runner,
            poll_attempts: 10,
            poll_interval: Duration::from_secs(1),
            user_unit_dir: Some(PathBuf::from(USER_SYSTEMD_UNIT_DIR)),
        }
    }

    pub fn with_user_unit_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.user_unit_dir = Some(dir.into());
        self
    }

    pub fn without_user_unit_dir(mut self) -> Self {
        self.user_unit_dir = None;
        self
    }

    fn save(&self, state: &DesktopTransitionState) -> Result<(), String> {
        let text = serde_json::to_string_pretty(state)
            .map_err(|e| format!("Failed serializing transition state: {e}"))?
            + "\n";
        write_private_file(&self.directory.join("state.json"), &text, 0o600)
    }

    fn load(&self) -> Result<DesktopTransitionState, String> {
        read_regular_json(
            &self.directory.join("state.json"),
            "reading transition state.json",
        )
    }

    fn resolve_safe_home_path(&self, relative: &str, action: &str) -> Result<PathBuf, String> {
        if relative.starts_with('/') {
            return Err(format!("Absolute transition path rejected: {relative}"));
        }
        let canonical_home = fs::canonicalize(&self.home).unwrap_or_else(|_| self.home.clone());
        let safe_rel = sanitize_root_relative_path(relative)?;
        let mut target = canonical_home.clone();
        for comp in safe_rel.components() {
            target.push(comp);
            match fs::symlink_metadata(&target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    return Err(format!(
                        "Refusing to {action} desktop file through symlink: {}",
                        target.display()
                    ));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(format!("Failed inspecting {}: {e}", target.display()));
                }
            }
        }
        if fs::symlink_metadata(&target).is_ok() {
            let canonical_target = fs::canonicalize(&target)
                .map_err(|e| format!("Failed resolving {}: {e}", target.display()))?;
            if !canonical_target.starts_with(&canonical_home) {
                return Err(format!(
                    "Desktop {action} path escapes home {}: {relative}",
                    canonical_home.display()
                ));
            }
        }
        Ok(target)
    }

    fn prepare_quiesce_state(
        &self,
        source: &Path,
        origins: Vec<(&str, PathBuf)>,
    ) -> Result<DesktopTransitionState, String> {
        let resolved_source = fs::canonicalize(source)
            .unwrap_or_else(|_| source.to_path_buf())
            .display()
            .to_string();

        let mut files = BTreeMap::new();
        for (relative, origin) in origins {
            let exists = match fs::symlink_metadata(&origin) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Refusing to quiesce desktop file through symlink: {}",
                            origin.display()
                        ));
                    }
                    true
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => {
                    return Err(format!("Failed inspecting {}: {e}", origin.display()));
                }
            };
            files.insert(relative.to_string(), exists);
            if exists {
                let target = self.directory.join("files").join(relative);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)
                        .map_err(|e| format!("mkdir backup dir failed: {e}"))?;
                }
                copy_regular_file_atomic(&origin, &target)?;
            }
        }

        let list_out = run_checked(
            self.runner,
            "systemctl",
            &["--user", "list-units", "--all", "--output=json"],
            &[],
        )?;
        let units: Vec<Value> = serde_json::from_str(&list_out.stdout)
            .map_err(|e| format!("Invalid JSON from systemctl list-units: {e}"))?;

        let mut old_units = Vec::new();
        for unit in units {
            let name = unit.get("unit").and_then(Value::as_str).unwrap_or("");
            let active = unit.get("active").and_then(Value::as_str).unwrap_or("");
            let matches_legacy = matches!(
                name,
                "tuxedo-power-tray.service" | "tuxedo-lightbar-tray.service"
            ) || name.starts_with("app-tuxedo-control-center-")
                || name.starts_with("app-tuxedo\\x2dcontrol\\x2dcenter@");
            if matches_legacy && matches!(active, "active" | "activating") {
                old_units.push(name.to_string());
            }
        }

        let state = DesktopTransitionState {
            source: resolved_source,
            phase: "quiescing".to_string(),
            files,
            old_units,
        };
        self.save(&state)?;
        Ok(state)
    }

    pub fn quiesce(&self, source: &Path) -> Result<DesktopTransitionState, String> {
        let mut origins = Vec::with_capacity(DESKTOP_FILES.len());
        for relative in DESKTOP_FILES {
            origins.push((relative, self.resolve_safe_home_path(relative, "quiesce")?));
        }

        create_private_dir(&self.directory, "Failed creating state dir")?;
        let _transition_lock = match acquire_dir_lock(&self.directory, "desktop transition") {
            Ok(guard) => guard,
            Err(err) => {
                let _ = fs::remove_dir_all(&self.directory);
                return Err(err);
            }
        };

        let mut state = match self.prepare_quiesce_state(source, origins) {
            Ok(state) => state,
            Err(err) => {
                let _ = fs::remove_dir_all(&self.directory);
                return Err(err);
            }
        };

        if !state.old_units.is_empty() {
            let mut stop_args: Vec<&str> = vec!["--user", "stop"];
            stop_args.extend(state.old_units.iter().map(String::as_str));
            // Keep persisted `phase = "quiescing"` state and backup files intact on stop failure
            // so `restore()` can recover any legacy units that were already stopped before failure.
            run_checked(self.runner, "systemctl", &stop_args, &[])?;
        }
        state.phase = "quiesced".to_string();
        self.save(&state)?;
        Ok(state)
    }

    pub fn activate(&self, preferences: &Path) -> Result<DesktopTransitionState, String> {
        let _transition_lock = acquire_dir_lock(&self.directory, "desktop transition")?;
        self.resolve_safe_home_path(".config/autostart/control-center.desktop", "activate")?;
        for relative in DESKTOP_FILES {
            self.resolve_safe_home_path(relative, "activate")?;
        }
        let mut state = self.load()?;
        for relative in state.files.keys() {
            self.resolve_safe_home_path(relative, "activate")?;
        }
        if state.phase != "quiesced" {
            return Err(format!(
                "Cannot activate desktop transition from phase '{}' (expected 'quiesced')",
                state.phase
            ));
        }
        if run_unchecked(self.runner, "systemctl", &["is-active", "uccd.service"])?.status != 0 {
            return Err("The system UCC daemon is not active".to_string());
        }

        let rollback_desktop_files = |st: &DesktopTransitionState| {
            let backup_files_root = self.directory.join("files");
            for (relative, existed) in &st.files {
                let target = match self.resolve_safe_home_path(relative, "rollback") {
                    Ok(t) => t,
                    Err(e) => {
                        eprintln!("warning: rollback resolve {relative} failed: {e}");
                        continue;
                    }
                };
                if *existed {
                    let safe_rel = match sanitize_root_relative_path(relative) {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("warning: rollback sanitize {relative} failed: {e}");
                            continue;
                        }
                    };
                    let mut cur = backup_files_root.clone();
                    let mut symlink_err = false;
                    if fs::symlink_metadata(&cur).is_ok_and(|m| m.file_type().is_symlink()) {
                        eprintln!(
                            "warning: refusing to rollback through symlink: {}",
                            cur.display()
                        );
                        continue;
                    }
                    for comp in safe_rel.components() {
                        cur.push(comp);
                        match fs::symlink_metadata(&cur) {
                            Ok(m) if m.file_type().is_symlink() => {
                                eprintln!(
                                    "warning: refusing to rollback through symlink: {}",
                                    cur.display()
                                );
                                symlink_err = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                eprintln!(
                                    "warning: rollback inspect {} failed: {e}",
                                    cur.display()
                                );
                                symlink_err = true;
                                break;
                            }
                        }
                    }
                    if !symlink_err {
                        if let Err(restore_err) = copy_regular_file_atomic(&cur, &target) {
                            eprintln!(
                                "warning: rollback restore {} failed: {restore_err}",
                                target.display()
                            );
                        }
                    }
                } else if let Err(rm_err) = fs::remove_file(&target) {
                    if rm_err.kind() != io::ErrorKind::NotFound {
                        eprintln!(
                            "warning: rollback remove {} failed: {rm_err}",
                            target.display()
                        );
                    }
                }
            }
        };

        let pref_str = preferences.display().to_string();
        if let Err(err) = run_checked(
            self.runner,
            "/usr/bin/ucc-gui",
            &["--import-preferences", &pref_str, "--preferences-only"],
            &[],
        ) {
            rollback_desktop_files(&state);
            return Err(err);
        }
        if let Err(err) = run_checked(self.runner, "systemctl", &["--user", "daemon-reload"], &[]) {
            rollback_desktop_files(&state);
            return Err(err);
        }

        let rollback_started = |units: &[(&str, bool)], st: &DesktopTransitionState| {
            for (prev_unit, was_packaged) in units.iter().rev() {
                if let Err(stop_err) =
                    run_unchecked(self.runner, "systemctl", &["--user", "stop", prev_unit])
                {
                    eprintln!("warning: rollback stop {prev_unit} failed: {stop_err}");
                }
                if *was_packaged {
                    if let Err(dis_err) =
                        run_unchecked(self.runner, "systemctl", &["--user", "disable", prev_unit])
                    {
                        eprintln!("warning: rollback disable {prev_unit} failed: {dis_err}");
                    }
                }
            }
            rollback_desktop_files(st);
        };

        let mut started_units: Vec<(&str, bool)> = Vec::with_capacity(DESKTOP_ACTIVATE_UNITS.len());
        for unit in DESKTOP_ACTIVATE_UNITS {
            let has_packaged_unit = self
                .user_unit_dir
                .as_ref()
                .is_some_and(|dir| dir.join(unit).is_file());
            let step_result = if has_packaged_unit {
                match run_checked(self.runner, "systemctl", &["--user", "enable", unit], &[]) {
                    Ok(_) => {
                        started_units.push((unit, true));
                        run_checked(self.runner, "systemctl", &["--user", "restart", unit], &[])
                    }
                    Err(e) => Err(e),
                }
            } else {
                let unit_flag = format!("--unit={unit}");
                let bin_name = unit.strip_suffix(".service").unwrap_or(unit);
                let bin_path = format!("/usr/bin/{bin_name}");
                let res = run_checked(
                    self.runner,
                    "systemd-run",
                    &["--user", "--collect", &unit_flag, &bin_path],
                    &[],
                );
                if res.is_ok() {
                    started_units.push((unit, false));
                }
                res
            };
            if let Err(err) = step_result {
                // Roll back any units enabled or started in this activation attempt.
                rollback_started(&started_units, &state);
                return Err(err);
            }
        }

        for attempt in 0..self.poll_attempts {
            let mut all_active = true;
            for unit in DESKTOP_ACTIVATE_UNITS {
                let is_active =
                    match run_unchecked(self.runner, "systemctl", &["--user", "is-active", unit]) {
                        Ok(out) => out,
                        Err(err) => {
                            rollback_started(&started_units, &state);
                            return Err(err);
                        }
                    };
                if is_active.status != 0 {
                    all_active = false;
                    break;
                }
            }
            if all_active {
                let desktop_override = match self
                    .resolve_safe_home_path(".config/autostart/control-center.desktop", "activate")
                {
                    Ok(path) => path,
                    Err(err) => {
                        rollback_started(&started_units, &state);
                        return Err(err);
                    }
                };
                if let Err(err) = write_private_file(
                    &desktop_override,
                    "[Desktop Entry]\nType=Application\nName=Control Center (replaced by UCC)\nHidden=true\n",
                    0o644,
                ) {
                    rollback_started(&started_units, &state);
                    return Err(err);
                }
                state.phase = "activated".to_string();
                if let Err(err) = self.save(&state) {
                    rollback_started(&started_units, &state);
                    if !state
                        .files
                        .contains_key(".config/autostart/control-center.desktop")
                    {
                        let _ = fs::remove_file(&desktop_override);
                    }
                    return Err(err);
                }
                return Ok(state);
            }
            if attempt + 1 < self.poll_attempts && !self.poll_interval.is_zero() {
                std::thread::sleep(self.poll_interval);
            }
        }

        rollback_started(&started_units, &state);
        Err("One or more UCC desktop clients failed to start".to_string())
    }

    pub fn restore(&self) -> Result<DesktopTransitionState, String> {
        let _transition_lock = acquire_dir_lock(&self.directory, "desktop transition")?;
        let mut state = self.load()?;
        if state.phase == "restored" {
            return Err("Desktop transition has already been restored".to_string());
        }

        // Preflight original desktop prerequisites before stopping UCC units or mutating $HOME.
        let launch_sh_to_run = if state.old_units.iter().any(|u| u.starts_with("tuxedo-")) {
            if run_unchecked(
                self.runner,
                "systemctl",
                &["is-active", "tuxedo-power.service"],
            )?
            .status
                != 0
            {
                return Err(
                    "Restore the system deployment before restarting original desktop clients"
                        .to_string(),
                );
            }
            // Normalize via `components()` so a trailing slash cannot bypass `lstat` symlink detection.
            let source_path: PathBuf = Path::new(&state.source).components().collect();
            let source_meta = fs::symlink_metadata(&source_path).map_err(|e| {
                format!(
                    "Failed inspecting original desktop source {}: {e}",
                    source_path.display()
                )
            })?;
            if source_meta.file_type().is_symlink() || !source_meta.is_dir() {
                return Err(format!(
                    "Refusing to launch from non-directory or symlinked source: {}",
                    source_path.display()
                ));
            }
            let canonical_source = fs::canonicalize(&source_path).map_err(|e| {
                format!(
                    "Failed canonicalizing original desktop source {}: {e}",
                    source_path.display()
                )
            })?;
            if canonical_source != source_path {
                return Err(format!(
                    "Refusing to launch from source with symlinked ancestor or non-canonical path: {} (resolved to {})",
                    source_path.display(),
                    canonical_source.display()
                ));
            }
            let launch_path = source_path.join("launch.sh");
            let launch_meta = fs::symlink_metadata(&launch_path).map_err(|e| {
                format!(
                    "Failed inspecting desktop launch script {}: {e}",
                    launch_path.display()
                )
            })?;
            if launch_meta.file_type().is_symlink() || !launch_meta.is_file() {
                return Err(format!(
                    "Refusing to execute symlinked or non-regular launch script: {}",
                    launch_path.display()
                ));
            }
            Some(launch_path)
        } else {
            None
        };

        // Preflight all restore targets and backup sources before stopping/disabling
        // user units or mutating any files under $HOME.
        let backup_files_root = self.directory.join("files");
        if state.files.values().any(|&existed| existed) {
            if let Ok(meta) = fs::symlink_metadata(&backup_files_root) {
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "Refusing to restore through symlink: {}",
                        backup_files_root.display()
                    ));
                }
            }
        }
        let mut restore_plan: Vec<(PathBuf, Option<(fs::File, fs::Metadata)>)> =
            Vec::with_capacity(state.files.len());
        for (relative, existed) in &state.files {
            let target = self.resolve_safe_home_path(relative, "restore")?;
            if let Ok(target_meta) = fs::symlink_metadata(&target) {
                if target_meta.is_dir() {
                    return Err(format!(
                        "Refusing to restore over existing directory: {}",
                        target.display()
                    ));
                }
            }
            if *existed {
                let safe_rel = sanitize_root_relative_path(relative)?;
                let mut cur = backup_files_root.clone();
                for comp in safe_rel.components() {
                    cur.push(comp);
                    let meta = fs::symlink_metadata(&cur).map_err(|e| {
                        format!(
                            "Failed inspecting backup restore path {}: {e}",
                            cur.display()
                        )
                    })?;
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "Refusing to restore through symlink: {}",
                            cur.display()
                        ));
                    }
                }
                let opened =
                    open_regular_file_nofollow(&cur, "opening for restore copy", "restore")?;
                restore_plan.push((target, Some(opened)));
            } else {
                restore_plan.push((target, None));
            }
        }

        let mut stop_args: Vec<&str> = vec!["--user", "stop"];
        stop_args.extend(DESKTOP_STOP_UNITS);
        let stop_out = run_unchecked(self.runner, "systemctl", &stop_args)?;
        if stop_out.status != 0 && !stop_out.stderr.trim().is_empty() {
            eprintln!(
                "warning: systemctl --user stop exited with {}: {}",
                stop_out.status,
                stop_out.stderr.trim()
            );
        }
        if self.user_unit_dir.is_some() && !DESKTOP_ACTIVATE_UNITS.is_empty() {
            let mut disable_args: Vec<&str> = vec!["--user", "disable"];
            disable_args.extend(DESKTOP_ACTIVATE_UNITS);
            let disable_out = run_unchecked(self.runner, "systemctl", &disable_args)?;
            if disable_out.status != 0 && !disable_out.stderr.trim().is_empty() {
                eprintln!(
                    "warning: systemctl --user disable exited with {}: {}",
                    disable_out.status,
                    disable_out.stderr.trim()
                );
            }
        }

        for (target, backup_src) in restore_plan {
            if let Some((mut src_file, src_meta)) = backup_src {
                copy_open_regular_file_atomic(&mut src_file, &src_meta, &target)?;
            } else {
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("Remove {} failed: {e}", target.display())),
                }
            }
        }
        run_checked(self.runner, "systemctl", &["--user", "daemon-reload"], &[])?;

        if let Some(launch_sh) = launch_sh_to_run {
            let _verified = open_regular_file_nofollow(
                &launch_sh,
                "verifying desktop launch script before exec",
                "execute",
            )?;
            drop(_verified);
            let launch_sh_str = launch_sh.display().to_string();
            run_checked(self.runner, "bash", &["--", &launch_sh_str], &[])?;
        }

        state.phase = "restored".to_string();
        self.save(&state)?;
        Ok(state)
    }
}

// ---------------------------------------------------------------------------
// 5. Capture gallery (`capture-gallery`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CaptureGalleryArgs {
    pub build_dir: PathBuf,
    pub output_dir: PathBuf,
}

/// Validates that a theme directory contains exact PNG stems matching `GALLERY_PAGES`.
pub fn verify_gallery_output(theme_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut actual_stems = BTreeSet::new();
    let mut files = Vec::new();
    for entry in fs::read_dir(theme_dir)
        .map_err(|e| format!("Failed reading gallery dir {}: {e}", theme_dir.display()))?
    {
        let entry = entry.map_err(|e| format!("Gallery dir entry error: {e}"))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("png") {
            let meta = fs::symlink_metadata(&path)
                .map_err(|e| format!("Failed inspecting gallery file {}: {e}", path.display()))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "Gallery entry {} must be a regular file (not a symlink or directory)",
                    path.display()
                ));
            }
            if meta.len() == 0 {
                return Err(format!(
                    "Gallery entry {} is empty (0 bytes)",
                    path.display()
                ));
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or("Invalid PNG stem")?
                .to_string();
            actual_stems.insert(stem);
            files.push(path);
        }
    }
    let expected: BTreeSet<String> = GALLERY_PAGES.iter().map(|s| (*s).to_string()).collect();
    if actual_stems != expected {
        return Err(format!(
            "Unexpected gallery files in {}: {actual_stems:?}",
            theme_dir.display()
        ));
    }
    files.sort();
    Ok(files)
}

fn read_workspace_release_version(repo_root: &Path) -> Result<String, String> {
    let cargo_toml = repo_root.join("Cargo.toml");
    let content = match crate::read_regular_to_string_nofollow(&cargo_toml) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(env!("CARGO_PKG_VERSION").to_string());
        }
        Err(e) => {
            return Err(format!("Failed reading {}: {e}", cargo_toml.display()));
        }
    };
    crate::read_workspace_package_version(&content)
        .map_err(|e| format!("{e} ({})", cargo_toml.display()))
}

fn read_build_version(version_h: &Path) -> Result<String, String> {
    let text = crate::read_regular_to_string_nofollow(version_h)
        .map_err(|e| format!("Failed reading {}: {e}", version_h.display()))?;
    for line in text.lines() {
        if let Some(rest) = line
            .trim()
            .strip_prefix("#define UCC_VERSION_FULL")
            .filter(|r| r.starts_with(char::is_whitespace))
        {
            let trimmed = rest.trim().trim_matches('"');
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err(format!(
        "Missing #define UCC_VERSION_FULL in {}",
        version_h.display()
    ))
}

pub fn capture_gallery(
    args: &CaptureGalleryArgs,
    repo_root: &Path,
    runner: &dyn CommandRunner,
) -> Result<Value, String> {
    let build = fs::canonicalize(&args.build_dir).map_err(|e| {
        format!(
            "Failed resolving build dir {}: {e}",
            args.build_dir.display()
        )
    })?;
    // Normalize trailing path separators so POSIX `lstat` never follows a symlinked output_dir
    // when invoked with a trailing slash (e.g. `.../out/`).
    let normalized_output_dir: PathBuf = args.output_dir.components().collect();
    if let Ok(meta) = fs::symlink_metadata(&normalized_output_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "Gallery output dir {} must be a real directory (not a symlink or file)",
                args.output_dir.display()
            ));
        }
    }
    fs::create_dir_all(&normalized_output_dir)
        .map_err(|e| format!("Failed creating {}: {e}", args.output_dir.display()))?;
    let out_meta = fs::symlink_metadata(&normalized_output_dir).map_err(|e| {
        format!(
            "Failed inspecting output dir {}: {e}",
            args.output_dir.display()
        )
    })?;
    if out_meta.file_type().is_symlink() || !out_meta.is_dir() {
        return Err(format!(
            "Gallery output dir {} must be a real directory (not a symlink)",
            args.output_dir.display()
        ));
    }
    let output = fs::canonicalize(&normalized_output_dir)
        .map_err(|e| format!("Failed resolving output dir: {e}"))?;

    let release_version = read_workspace_release_version(repo_root)?;
    let build_version = read_build_version(&build.join("include/version.h"))?;
    let audit_script = repo_root
        .join("tests/run_gui_audit_test.sh")
        .display()
        .to_string();
    let audit_bin = build.join("bin/test_gui_audit").display().to_string();

    let mut image_hashes = Map::new();
    for theme in ["light", "dark"] {
        let folder = output.join(theme);
        if let Ok(meta) = fs::symlink_metadata(&folder) {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(format!(
                    "Gallery theme dir {} must be a real directory (not a symlink or file)",
                    folder.display()
                ));
            }
        }
        fs::create_dir_all(&folder)
            .map_err(|e| format!("Failed creating theme dir {}: {e}", folder.display()))?;
        let folder_meta = fs::symlink_metadata(&folder)
            .map_err(|e| format!("Failed inspecting theme dir {}: {e}", folder.display()))?;
        if folder_meta.file_type().is_symlink() || !folder_meta.is_dir() {
            return Err(format!(
                "Gallery theme dir {} must be a real directory (not a symlink)",
                folder.display()
            ));
        }
        for entry in fs::read_dir(&folder)
            .map_err(|e| format!("Failed reading theme dir {}: {e}", folder.display()))?
        {
            let entry = entry.map_err(|e| format!("Theme dir entry error: {e}"))?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("png") {
                let meta = fs::symlink_metadata(&path).map_err(|e| {
                    format!(
                        "Failed inspecting stale gallery file {}: {e}",
                        path.display()
                    )
                })?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(format!(
                        "Refusing to remove symlinked or non-regular gallery entry: {}",
                        path.display()
                    ));
                }
                fs::remove_file(&path).map_err(|e| {
                    format!("Failed removing stale gallery file {}: {e}", path.display())
                })?;
            }
        }
        let folder_str = folder.display().to_string();
        run_checked(
            runner,
            "dbus-run-session",
            &[
                "--",
                "bash",
                "--",
                &audit_script,
                &audit_bin,
                "renderReleaseGallery",
            ],
            &[
                ("UCC_AUDIT_THEME", theme),
                ("UCC_SCREENSHOT_DIR", &folder_str),
            ],
        )?;
        for png in verify_gallery_output(&folder)? {
            let rel = png
                .strip_prefix(&output)
                .map_err(|e| format!("Strip prefix failed: {e}"))?
                .display()
                .to_string();
            image_hashes.insert(rel, Value::String(file_sha256(&png)?));
        }
    }

    let repo_str = repo_root.display().to_string();
    let commit = run_checked(runner, "git", &["-C", &repo_str, "rev-parse", "HEAD"], &[])?
        .stdout
        .trim()
        .to_string();
    let qt_version = run_checked(runner, "pkg-config", &["--modversion", "Qt6Core"], &[])?
        .stdout
        .trim()
        .to_string();

    let manifest = json!({
        "release": release_version,
        "buildVersion": build_version,
        "sourceCommit": commit,
        "qtVersion": qt_version,
        "viewport": [1440, 1000],
        "platform": "offscreen",
        "data": "isolated test fixture; no live hardware writes",
        "files": Value::Object(image_hashes),
    });
    write_private_file(
        &output.join("manifest.json"),
        &(serde_json::to_string_pretty(&manifest).unwrap() + "\n"),
        0o644,
    )?;
    Ok(manifest)
}

// ---------------------------------------------------------------------------
// 6. Strict parser-check (`parser-check`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParserCheckReport {
    pub versions_matched: usize,
    pub json_files_checked: usize,
    pub sbom_components: usize,
    pub importer_self_test: bool,
}

struct JsonScanner<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonScanner<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn parse_string(&mut self) -> Result<std::borrow::Cow<'a, str>, String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("Expected JSON string".to_string());
        }
        self.pos += 1;
        let start = self.pos;
        let mut decoded: Option<String> = None;
        let mut raw_from = start;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let tail = &self.input[raw_from..self.pos];
                self.pos += 1;
                return Ok(match decoded {
                    None => std::borrow::Cow::Borrowed(tail),
                    Some(mut s) => {
                        s.push_str(tail);
                        std::borrow::Cow::Owned(s)
                    }
                });
            }
            if b == b'\\' {
                let buf = decoded.get_or_insert_with(String::new);
                buf.push_str(&self.input[raw_from..self.pos]);
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or("Unterminated escape in JSON string")?;
                match esc {
                    b'"' => buf.push('"'),
                    b'\\' => buf.push('\\'),
                    b'/' => buf.push('/'),
                    b'b' => buf.push('\x08'),
                    b'f' => buf.push('\x0c'),
                    b'n' => buf.push('\n'),
                    b'r' => buf.push('\r'),
                    b't' => buf.push('\t'),
                    b'u' => {
                        let hex = self
                            .bytes
                            .get(self.pos + 1..self.pos + 5)
                            .and_then(|s| std::str::from_utf8(s).ok())
                            .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                            .ok_or("Invalid unicode escape in JSON string")?;
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| "Invalid hex unicode escape in JSON".to_string())?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if self.bytes.get(self.pos + 5..self.pos + 7) != Some(b"\\u") {
                                return Err("Unpaired UTF-16 high surrogate in JSON".to_string());
                            }
                            let low_hex = self
                                .bytes
                                .get(self.pos + 7..self.pos + 11)
                                .and_then(|s| std::str::from_utf8(s).ok())
                                .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
                                .ok_or("Invalid unicode escape in JSON string")?;
                            let low = u32::from_str_radix(low_hex, 16)
                                .map_err(|_| "Invalid hex unicode escape in JSON".to_string())?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err("Invalid UTF-16 surrogate pair in JSON".to_string());
                            }
                            let combined = 0x10000 + (((code - 0xD800) << 10) | (low - 0xDC00));
                            if let Some(ch) = char::from_u32(combined) {
                                buf.push(ch);
                            }
                            self.pos += 10;
                        } else if let Some(ch) = char::from_u32(code) {
                            buf.push(ch);
                            self.pos += 4;
                        } else {
                            return Err("Unpaired UTF-16 low surrogate in JSON".to_string());
                        }
                    }
                    _ => return Err("Invalid escape in JSON string".to_string()),
                }
                self.pos += 1;
                raw_from = self.pos;
                continue;
            }
            self.pos += 1;
        }
        Err("Unterminated JSON string".to_string())
    }

    fn skip_string(&mut self) -> Result<(), String> {
        self.skip_ws();
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("Expected JSON string".to_string());
        }
        self.pos += 1;
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b'"' => {
                    self.pos += 1;
                    return Ok(());
                }
                b'\\' => self.pos += 2,
                _ => self.pos += 1,
            }
        }
        Err("Unterminated JSON string".to_string())
    }

    fn scan_value(
        &mut self,
        path: &mut String,
        duplicates: &mut Vec<String>,
    ) -> Result<(), String> {
        self.skip_ws();
        let b = *self.bytes.get(self.pos).ok_or("Unexpected end of JSON")?;
        match b {
            b'{' => {
                self.pos += 1;
                self.skip_ws();
                let mut seen: std::collections::HashSet<std::borrow::Cow<'a, str>> =
                    std::collections::HashSet::new();
                if self.bytes.get(self.pos) == Some(&b'}') {
                    self.pos += 1;
                    return Ok(());
                }
                let saved_len = path.len();
                loop {
                    let key = self.parse_string()?;
                    let is_dup = !seen.insert(key.clone());
                    self.skip_ws();
                    if self.bytes.get(self.pos) != Some(&b':') {
                        return Err("Expected ':' in JSON object".to_string());
                    }
                    self.pos += 1;
                    self.skip_ws();
                    let next = self.bytes.get(self.pos).copied();
                    let is_container = matches!(next, Some(b'{' | b'['));
                    if is_dup || is_container {
                        if !path.is_empty() {
                            path.push('.');
                        }
                        path.push_str(&key);
                        if is_dup {
                            duplicates.push(path.clone());
                        }
                    }
                    let res = self.scan_value(path, duplicates);
                    path.truncate(saved_len);
                    res?;
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(&b',') => self.pos += 1,
                        Some(&b'}') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("Expected ',' or '}' in JSON object".to_string()),
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                self.skip_ws();
                if self.bytes.get(self.pos) == Some(&b']') {
                    self.pos += 1;
                    return Ok(());
                }
                let saved_len = path.len();
                let mut idx = 0_usize;
                loop {
                    self.skip_ws();
                    if matches!(self.bytes.get(self.pos), Some(b'{' | b'[')) {
                        use std::fmt::Write as _;
                        let _ = write!(path, "[{idx}]");
                    }
                    let res = self.scan_value(path, duplicates);
                    path.truncate(saved_len);
                    res?;
                    idx += 1;
                    self.skip_ws();
                    match self.bytes.get(self.pos) {
                        Some(&b',') => self.pos += 1,
                        Some(&b']') => {
                            self.pos += 1;
                            return Ok(());
                        }
                        _ => return Err("Expected ',' or ']' in JSON array".to_string()),
                    }
                }
            }
            b'"' => self.skip_string(),
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err("Invalid JSON literal".to_string())
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    Ok(())
                } else {
                    Err("Invalid JSON literal".to_string())
                }
            }
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    Ok(())
                } else {
                    Err("Invalid JSON literal".to_string())
                }
            }
            b'-' | b'0'..=b'9' => {
                while self.pos < self.bytes.len()
                    && matches!(
                        self.bytes[self.pos],
                        b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                    )
                {
                    self.pos += 1;
                }
                Ok(())
            }
            other => Err(format!("Unexpected JSON byte: {other}")),
        }
    }
}

fn scan_duplicate_json_keys(input: &str) -> Result<Vec<String>, String> {
    let mut scanner = JsonScanner::new(input);
    let mut duplicates = Vec::new();
    let mut path_buf = String::new();
    scanner.scan_value(&mut path_buf, &mut duplicates)?;
    scanner.skip_ws();
    if scanner.pos != scanner.bytes.len() {
        return Err("Trailing characters after JSON document".to_string());
    }
    Ok(duplicates)
}

/// Scans a JSON string and returns a list of duplicate object key paths.
pub fn find_duplicate_json_keys(input: &str) -> Result<Vec<String>, String> {
    serde_json::from_str::<serde::de::IgnoredAny>(input)
        .map_err(|e| format!("Invalid JSON syntax: {e}"))?;
    scan_duplicate_json_keys(input)
}

/// Verifies CycloneDX 1.5 SBOM structure and unique component PURLs.
pub fn verify_cyclonedx_sbom_json(sbom_text: &str) -> Result<usize, String> {
    #[derive(Deserialize)]
    struct SbomComponent<'a> {
        #[serde(rename = "type", borrow)]
        comp_type: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        name: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        purl: Option<std::borrow::Cow<'a, str>>,
    }
    #[derive(Deserialize)]
    struct SbomMetaComponent<'a> {
        #[serde(borrow)]
        name: Option<std::borrow::Cow<'a, str>>,
    }
    #[derive(Deserialize)]
    struct SbomMetadata<'a> {
        #[serde(borrow)]
        component: Option<SbomMetaComponent<'a>>,
    }
    #[derive(Deserialize)]
    struct SbomDoc<'a> {
        #[serde(rename = "bomFormat", borrow)]
        bom_format: Option<std::borrow::Cow<'a, str>>,
        #[serde(rename = "specVersion", borrow)]
        spec_version: Option<std::borrow::Cow<'a, str>>,
        #[serde(borrow)]
        metadata: Option<SbomMetadata<'a>>,
        #[serde(borrow)]
        components: Option<Vec<SbomComponent<'a>>>,
    }

    let doc: SbomDoc<'_> =
        serde_json::from_str(sbom_text).map_err(|e| format!("Invalid JSON syntax: {e}"))?;
    let duplicates = scan_duplicate_json_keys(sbom_text)?;
    if !duplicates.is_empty() {
        return Err(format!("Duplicate keys in SBOM JSON: {duplicates:?}"));
    }
    if doc.bom_format.as_deref() != Some("CycloneDX") || doc.spec_version.as_deref() != Some("1.5")
    {
        return Err("SBOM missing CycloneDX 1.5 header".to_string());
    }
    if doc
        .metadata
        .as_ref()
        .and_then(|m| m.component.as_ref())
        .and_then(|c| c.name.as_deref())
        != Some("ucc-rusted")
    {
        return Err("SBOM metadata.component.name must be ucc-rusted".to_string());
    }
    let components = doc.components.ok_or("SBOM missing components array")?;
    if components.is_empty() {
        return Err("SBOM components array must not be empty".to_string());
    }
    let mut seen_purls: BTreeSet<&str> = BTreeSet::new();
    for comp in &components {
        let comp_type = comp
            .comp_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("SBOM component missing non-empty type")?;
        let _ = comp_type;
        let comp_name = comp
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("SBOM component missing non-empty name")?;
        let _ = comp_name;
        let purl = comp.purl.as_deref().ok_or("SBOM component missing purl")?;
        if purl != purl.trim() || !purl.starts_with("pkg:") || purl.trim().len() <= 4 {
            return Err(format!("Invalid SBOM component purl: {purl:?}"));
        }
        if !seen_purls.insert(purl) {
            return Err(format!("Duplicate SBOM purl: {purl}"));
        }
    }
    Ok(components.len())
}

pub fn run_parser_check(
    repo_root: &Path,
    versions_matched: usize,
    sbom_text: &str,
) -> Result<ParserCheckReport, String> {
    let json_targets = [
        "docs/rust/baseline-manifest.json",
        "docs/rust/execution/backlog.json",
        "docs/rust/execution/dbus-status.json",
        "docs/rust/execution/environment.json",
        "docs/rust/execution/feature-status.json",
        "docs/rust/execution/findings.json",
        "docs/rust/execution/gui-status.json",
        "docs/rust/execution/intentional-differences.json",
        "docs/rust/execution/ownership.json",
        "docs/rust/execution/state.json",
        "ucc-gnome/metadata.json",
    ];
    for rel in json_targets {
        let path = repo_root.join(rel);
        let text = crate::read_regular_to_string_nofollow(&path)
            .map_err(|e| format!("Failed reading {}: {e}", path.display()))?;
        let dups = find_duplicate_json_keys(&text)
            .map_err(|e| format!("{} failed JSON validation: {e}", path.display()))?;
        if !dups.is_empty() {
            return Err(format!(
                "Duplicate JSON keys in {}: {dups:?}",
                path.display()
            ));
        }
    }

    let sbom_components = verify_cyclonedx_sbom_json(sbom_text)?;

    // Self-check offline importer invariant in memory (reject unknown LED, accept balanced conversion).
    let data = OfflineUserData {
        config: json!({
            "settings": {
                "ac": { "tuxedo_profile_id": "p", "cpu_profile": "balanced" },
                "type_c": { "tuxedo_profile_id": "p", "cpu_profile": "balanced" },
                "bat": { "tuxedo_profile_id": "p", "cpu_profile": "power-saver" }
            },
            "devices": []
        }),
        keyboard_colors: json!({ "0": [10, 20, 30] }),
        lightbar: json!({}),
        gui_settings: json!({ "theme": "system", "start_minimized": false }),
    };
    let caps = json!({ "zones": 1, "maxBrightness": 50, "ledIds": [0] });
    let base = json!({ "profiles": { "p": { "id": "p", "name": "Base", "fan": {} } } });
    let converted = convert_offline_import(&data, &base, &caps, None)
        .map_err(|e| format!("Offline importer self-check failed: {e}"))?;
    if converted.report["importedKeys"].as_u64() != Some(1) {
        return Err("Offline importer self-check returned unexpected count".to_string());
    }
    let bad_caps = json!({ "zones": 1, "maxBrightness": 50, "ledIds": [7] });
    if convert_offline_import(&data, &base, &bad_caps, None).is_ok() {
        return Err("Offline importer self-check failed to reject mismatched LED".to_string());
    }

    Ok(ParserCheckReport {
        versions_matched,
        json_files_checked: json_targets.len(),
        sbom_components,
        importer_self_test: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct MockRunner {
        calls: RefCell<Vec<(String, Vec<String>)>>,
    }

    impl CommandRunner for MockRunner {
        fn run_with_env(
            &self,
            program: &str,
            args: &[String],
            _envs: &[(&str, &str)],
        ) -> Result<CmdOutput, String> {
            self.calls
                .borrow_mut()
                .push((program.to_string(), args.to_vec()));
            if program == "systemctl" && args.iter().any(|a| a == "--output=json") {
                return Ok(CmdOutput::ok("[]"));
            }
            Ok(CmdOutput::ok("active\n"))
        }
    }

    #[test]
    fn packaged_user_systemd_units_match_constants_and_contract() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let unit_names: Vec<&str> = USER_SYSTEMD_UNITS.iter().map(|(name, _)| *name).collect();
        assert_eq!(unit_names.as_slice(), DESKTOP_ACTIVATE_UNITS);
        assert_eq!(USER_SYSTEMD_UNIT_DIR, "/usr/lib/systemd/user");

        for (unit_name, rel_path) in USER_SYSTEMD_UNITS {
            let content = fs::read_to_string(root.join(rel_path))
                .unwrap_or_else(|e| panic!("missing {rel_path}: {e}"));
            let bin_name = unit_name.strip_suffix(".service").unwrap();
            assert!(
                content.contains("PartOf=graphical-session.target"),
                "{rel_path} must declare PartOf=graphical-session.target"
            );
            assert!(
                content.contains("After=graphical-session.target"),
                "{rel_path} must order After=graphical-session.target"
            );
            assert!(
                content.contains("Restart=on-failure"),
                "{rel_path} must declare Restart=on-failure"
            );
            assert!(
                content.contains(&format!("ExecStart=/usr/bin/{bin_name}")),
                "{rel_path} must invoke /usr/bin/{bin_name}"
            );
            assert!(
                content.contains("WantedBy=graphical-session.target"),
                "{rel_path} must install into graphical-session.target"
            );
        }
    }

    #[test]
    fn install_user_systemd_units_stages_both_units_with_0644_permissions() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let tmp = tempfile::tempdir().unwrap();
        let installed = install_user_systemd_units(&root, tmp.path()).unwrap();
        assert_eq!(installed.len(), 2);
        for (unit_name, _) in USER_SYSTEMD_UNITS {
            let dst = tmp.path().join("lib/systemd/user").join(unit_name);
            assert!(dst.is_file(), "expected staged unit {}", dst.display());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o644);
            }
        }
    }

    #[test]
    fn desktop_transition_uses_installed_user_units_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let source = tmp.path().join("old-tcc");
        let state_dir = tmp.path().join("state");
        let unit_dir = tmp.path().join("usr/lib/systemd/user");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&unit_dir).unwrap();
        for unit in DESKTOP_ACTIVATE_UNITS {
            fs::write(unit_dir.join(unit), "[Unit]\nDescription=Test\n").unwrap();
        }
        let prefs = tmp.path().join("prefs.json");
        fs::write(&prefs, "{}").unwrap();

        let runner = MockRunner::default();
        let mut transition =
            DesktopTransition::new(&state_dir, &home, &runner).with_user_unit_dir(&unit_dir);
        transition.poll_interval = Duration::ZERO;

        transition.quiesce(&source).unwrap();
        let activated = transition.activate(&prefs).unwrap();
        assert_eq!(activated.phase, "activated");
        transition.restore().unwrap();

        let calls = runner.calls.borrow();
        assert!(
            !calls.iter().any(|(prog, _)| prog == "systemd-run"),
            "should not use systemd-run when packaged user units exist"
        );
        for unit in DESKTOP_ACTIVATE_UNITS {
            assert!(
                calls
                    .iter()
                    .any(|(p, a)| p == "systemctl" && a == &["--user", "enable", unit]),
                "expected systemctl --user enable {unit}"
            );
            assert!(
                calls
                    .iter()
                    .any(|(p, a)| p == "systemctl" && a == &["--user", "restart", unit]),
                "expected systemctl --user restart {unit}"
            );
        }
        assert!(calls.iter().any(|(p, a)| p == "systemctl"
            && a == &[
                "--user",
                "disable",
                "ucc-desktop-tray.service",
                "ucc-session-agent.service"
            ]));
    }

    #[test]
    fn restart_user_units_reloads_and_try_restarts_activate_units() {
        let runner = MockRunner::default();
        restart_user_units(&runner).unwrap();
        let calls = runner.calls.borrow();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0],
            (
                "systemctl".to_string(),
                vec!["--user".to_string(), "daemon-reload".to_string()]
            )
        );
        assert_eq!(
            calls[1],
            (
                "systemctl".to_string(),
                vec![
                    "--user".to_string(),
                    "try-restart".to_string(),
                    "ucc-desktop-tray.service".to_string(),
                    "ucc-session-agent.service".to_string(),
                ]
            )
        );
    }

    #[test]
    fn parse_cmake_version_scoped_to_project_and_sanitizes_prerelease() {
        let cmake = concat!(
            "find_package(Qt6\n  VERSION 9.9.9\n)\n",
            "project( ucc\n  VERSION 1.2.0\n  LANGUAGES CXX\n)\n",
            "set( UCC_PRERELEASE_EXTRA \"ignored\" )\n",
            "set( UCC_PRERELEASE \"rc.1\" )\n",
        );
        assert_eq!(parse_cmake_version(cmake).unwrap(), "1.2.0rc1");

        let stable = "project(ucc VERSION 1.2.0 LANGUAGES CXX)\nset( UCC_PRERELEASE \"\" )\n";
        assert_eq!(parse_cmake_version(stable).unwrap(), "1.2.0");

        let missing = "find_package(Qt6\n  VERSION 6.7.0\n)\nproject(ucc LANGUAGES CXX)\n";
        assert!(parse_cmake_version(missing).is_err());

        let with_desc_parens_and_unquoted = concat!(
            "project(ucc\n",
            "  DESCRIPTION \"Uniwill Control Center (UCC)\"\n",
            "  VERSION\n",
            "    1.2.0\n",
            "  LANGUAGES CXX\n",
            ")\n",
            "set(UCC_PRERELEASE rc-1)\n",
        );
        assert_eq!(
            parse_cmake_version(with_desc_parens_and_unquoted).unwrap(),
            "1.2.0rc1"
        );
    }

    #[test]
    fn parse_junit_xml_skips_cdata_comments_and_quoted_gt() {
        let tmp = tempfile::tempdir().unwrap();
        let xml_path = tmp.path().join("junit.xml");
        fs::write(
            &xml_path,
            concat!(
                "<testsuite>",
                "<!-- <testcase name=\"commented_out\"><failure/></testcase> -->",
                "<testcase name=\"a > b\" />",
                "<testcase name=\"cdata_ok\"><system-out><![CDATA[<failure/> </testcase>]]></system-out></testcase>",
                "<testcase name=\"comment_ok\"><!-- <error/> --></testcase>",
                "<testcase name=\"real_fail\"><failure message=\"x > y\"/></testcase>",
                "</testsuite>",
            ),
        )
        .unwrap();
        let summary = parse_junit_xml(&xml_path).unwrap();
        assert_eq!(summary.total, 4);
        assert_eq!(summary.failed_names, vec!["real_fail"]);
    }

    #[test]
    fn extract_xml_attr_skips_quoted_values_and_handles_spaces_around_equals() {
        let tag = r#"<testcase classname="suite name='test_gui_audit'" name="test_critical">"#;
        assert_eq!(
            extract_xml_attr(tag, "name").as_deref(),
            Some("test_critical")
        );
        assert_eq!(
            extract_xml_attr(tag, "classname").as_deref(),
            Some("suite name='test_gui_audit'")
        );

        let spaced =
            r#"<testcase classname = "suite name='test_gui_audit'" name = 'test_critical' />"#;
        assert_eq!(
            extract_xml_attr(spaced, "name").as_deref(),
            Some("test_critical")
        );
    }

    #[cfg(unix)]
    #[test]
    fn desktop_transition_quiesce_and_activate_reject_symlinks() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("old-tcc");
        let outside = tmp.path().join("outside");
        let prefs = tmp.path().join("prefs.json");
        fs::create_dir_all(&source).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(&prefs, "{}").unwrap();

        // 1. Dangling symlink at desktop file path must be rejected by quiesce()
        let home_dangling = tmp.path().join("home-dangling");
        let autostart_dangling = home_dangling.join(".config/autostart");
        fs::create_dir_all(&autostart_dangling).unwrap();
        symlink(
            outside.join("nonexistent.desktop"),
            autostart_dangling.join("control-center.desktop"),
        )
        .unwrap();
        let runner = MockRunner::default();
        let transition_dangling =
            DesktopTransition::new(&tmp.path().join("state-dangling"), &home_dangling, &runner);
        let err = transition_dangling.quiesce(&source).unwrap_err();
        assert!(
            err.contains("symlink"),
            "expected symlink rejection for dangling symlink in quiesce, got: {err}"
        );

        // 2. Symlinked parent directory under home must be rejected by quiesce()
        let home_dirlink = tmp.path().join("home-dirlink");
        fs::create_dir_all(home_dirlink.join(".config")).unwrap();
        symlink(&outside, home_dirlink.join(".config/autostart")).unwrap();
        let transition_dirlink =
            DesktopTransition::new(&tmp.path().join("state-dirlink"), &home_dirlink, &runner);
        let err = transition_dirlink.quiesce(&source).unwrap_err();
        assert!(
            err.contains("symlink"),
            "expected symlink rejection for parent dir in quiesce, got: {err}"
        );

        // 3. Symlink introduced before activate() must be rejected without writing outside home
        let home_act = tmp.path().join("home-act");
        fs::create_dir_all(&home_act).unwrap();
        let mut transition_act =
            DesktopTransition::new(&tmp.path().join("state-act"), &home_act, &runner)
                .without_user_unit_dir();
        transition_act.poll_interval = Duration::ZERO;
        transition_act.quiesce(&source).unwrap();

        fs::create_dir_all(home_act.join(".config")).unwrap();
        symlink(&outside, home_act.join(".config/autostart")).unwrap();
        let err = transition_act.activate(&prefs).unwrap_err();
        assert!(
            err.contains("symlink"),
            "expected symlink rejection in activate, got: {err}"
        );
        assert!(!outside.join("control-center.desktop").exists());
    }

    #[test]
    fn from_backup_enforces_deployments_containment_and_rollback_rejects_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sysroot");
        let deployments = root.join("var/lib/ucc/deployments");
        let valid_backup = deployments.join("20261206-1");
        let outside_backup = tmp.path().join("outside-backup");
        fs::create_dir_all(&valid_backup).unwrap();
        fs::create_dir_all(&outside_backup).unwrap();

        let state = DeploymentState {
            phase: "installed".to_string(),
            package: "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst".to_string(),
            manifest: json!({}),
            package_installed: true,
            package_install_started: true,
            services_touched: false,
            units: BTreeMap::new(),
        };
        let state_json = serde_json::to_string_pretty(&state).unwrap();
        fs::write(valid_backup.join("state.json"), &state_json).unwrap();
        fs::write(outside_backup.join("state.json"), &state_json).unwrap();
        fs::write(deployments.join("state.json"), &state_json).unwrap();

        let runner = MockRunner::default();
        let err_outside = DeploymentManager::from_backup(&outside_backup, &root, &runner)
            .err()
            .expect("outside backup must be rejected");
        assert!(
            err_outside.contains("Refusing backup outside"),
            "unexpected error: {err_outside}"
        );
        assert!(DeploymentManager::from_backup(&deployments, &root, &runner).is_err());

        let mut mgr = DeploymentManager::from_backup(&valid_backup, &root, &runner)
            .expect("backup strictly inside deployments dir must succeed");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let secret_dir = tmp.path().join("secret");
            fs::create_dir_all(&secret_dir).unwrap();
            fs::write(secret_dir.join("leak"), b"sensitive").unwrap();
            fs::create_dir_all(valid_backup.join("etc")).unwrap();
            symlink(&secret_dir, valid_backup.join("etc/ucc")).unwrap();

            let err_sym = mgr
                .rollback()
                .expect_err("rollback must reject symlinked backup/etc/ucc");
            assert!(
                err_sym.contains("symlink"),
                "expected symlink rejection in rollback, got: {err_sym}"
            );
            assert!(!root.join("etc/ucc/leak").exists());
        }
        #[cfg(not(unix))]
        let _ = &mut mgr;
    }

    #[test]
    fn from_backup_rejects_nested_subdirectory_inside_backup_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("sysroot");
        let deployments = root.join("var/lib/ucc/deployments");
        let valid_backup = deployments.join("20261206-1");
        let nested_backup = valid_backup.join("inputs/nested");
        fs::create_dir_all(&nested_backup).unwrap();

        let state = DeploymentState {
            phase: "installed".to_string(),
            package: "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst".to_string(),
            manifest: json!({}),
            package_installed: true,
            package_install_started: true,
            services_touched: false,
            units: BTreeMap::new(),
        };
        let state_json = serde_json::to_string_pretty(&state).unwrap();
        fs::write(valid_backup.join("state.json"), &state_json).unwrap();
        fs::write(nested_backup.join("state.json"), &state_json).unwrap();

        let runner = MockRunner::default();
        let err_nested = DeploymentManager::from_backup(&nested_backup, &root, &runner)
            .err()
            .expect("nested subdirectory inside backup dir must be rejected");
        assert!(
            err_nested.contains("Refusing backup outside"),
            "unexpected error for nested backup subdir: {err_nested}"
        );
    }

    #[test]
    fn parse_pkgbuild_epoch_strips_comments_quotes_and_rejects_invalid() {
        assert_eq!(
            parse_pkgbuild_epoch("pkgname=ucc\nepoch=2 # comment\n").unwrap(),
            "2"
        );
        assert_eq!(parse_pkgbuild_epoch("epoch=\"3\" # quoted\n").unwrap(), "3");
        assert_eq!(parse_pkgbuild_epoch("epoch='0'\n").unwrap(), "0");
        assert_eq!(parse_pkgbuild_epoch("epoch=00\n").unwrap(), "0");
        assert_eq!(parse_pkgbuild_epoch("epoch=\"007\"\n").unwrap(), "7");
        assert_eq!(
            parse_pkgbuild_epoch("pkgname=ucc\nepoch=2\nbuild() {\n  epoch=0\n\tepoch=9\n}\n")
                .unwrap(),
            "2"
        );
        assert_eq!(
            parse_pkgbuild_epoch("pkgname=ucc\nbuild() {\n  epoch=5\n}\n").unwrap(),
            "0"
        );
        assert_eq!(parse_pkgbuild_epoch("pkgname=ucc\n").unwrap(), "0");
        assert!(parse_pkgbuild_epoch("epoch=-1\n").is_err());
        assert!(parse_pkgbuild_epoch("epoch=abc\n").is_err());
        assert!(parse_pkgbuild_epoch("epoch=\"1\n").is_err());
        assert!(parse_pkgbuild_epoch("epoch=\"\"\n").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn install_creates_deployments_root_with_0700_permissions() {
        use std::os::unix::fs::PermissionsExt;

        struct FirstInstallRunner;
        impl CommandRunner for FirstInstallRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "error: package 'ucc-rusted' was not found".to_string(),
                    });
                }
                Ok(CmdOutput::ok("inactive\n"))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        fs::create_dir_all(&sysroot).unwrap();
        let bundle = tmp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
        let pkg_bytes = b"dummy-pkg";
        let caps_bytes = b"{}";
        fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
        fs::write(
            bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": crate::sha256_hex(pkg_bytes),
                "capabilitiesSha256": crate::sha256_hex(caps_bytes),
                "inputs": [],
            }))
            .unwrap(),
        )
        .unwrap();

        let deployments_root = sysroot.join("var/lib/ucc/deployments");
        assert!(!deployments_root.exists());

        let runner = FirstInstallRunner;
        let mut mgr = DeploymentManager::new(&bundle, &sysroot, &runner);
        // `install()` creates `deployments_root` (0o700) and `backup` (0o700) before invoking
        // package install steps; even if later post-install checks fail under the minimal runner,
        // `deployments_root` must already exist with strict 0o700 permissions.
        let _ = mgr.install();

        let meta = fs::symlink_metadata(&deployments_root)
            .expect("deployments_root must be created by install()");
        assert!(meta.is_dir());
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o700,
            "deployments_root must have mode 0o700"
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_dir_recursive_rejects_symlinked_destination_directories() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("top.txt"), b"top").unwrap();
        fs::write(src.join("sub/nested.txt"), b"nested").unwrap();

        // Top-level symlinked destination directory.
        let target_top = tmp.path().join("target_top");
        fs::create_dir_all(&target_top).unwrap();
        let dst_symlink = tmp.path().join("dst_symlink");
        symlink(&target_top, &dst_symlink).unwrap();

        let err = copy_dir_recursive(&src, &dst_symlink)
            .expect_err("symlinked destination directory must be rejected");
        assert!(
            err.contains("symlink"),
            "expected symlink rejection error, got: {err}"
        );
        assert!(!target_top.join("top.txt").exists());

        // Nested symlinked destination subdirectory.
        let target_nested = tmp.path().join("target_nested");
        fs::create_dir_all(&target_nested).unwrap();
        let dst_real = tmp.path().join("dst_real");
        fs::create_dir_all(&dst_real).unwrap();
        symlink(&target_nested, dst_real.join("sub")).unwrap();

        let err_nested = copy_dir_recursive(&src, &dst_real)
            .expect_err("nested symlinked destination directory must be rejected");
        assert!(
            err_nested.contains("symlink"),
            "expected nested symlink rejection error, got: {err_nested}"
        );
        assert!(!target_nested.join("nested.txt").exists());
    }

    #[test]
    fn verify_gallery_output_rejects_non_regular_png_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let theme_dir = tmp.path().join("dark");
        fs::create_dir_all(&theme_dir).unwrap();
        for page in GALLERY_PAGES {
            fs::write(theme_dir.join(format!("{page}.png")), b"png").unwrap();
        }
        assert_eq!(
            verify_gallery_output(&theme_dir).unwrap().len(),
            GALLERY_PAGES.len()
        );

        // Replace one PNG with a 0-byte regular file.
        let first_png = theme_dir.join(format!("{}.png", GALLERY_PAGES[0]));
        fs::write(&first_png, b"").unwrap();
        let empty_err =
            verify_gallery_output(&theme_dir).expect_err("0-byte *.png must be rejected");
        assert!(
            empty_err.contains("0 bytes"),
            "unexpected error for 0-byte png entry: {empty_err}"
        );

        // Replace one PNG with a directory named `<page>.png`.
        fs::remove_file(&first_png).unwrap();
        fs::create_dir(&first_png).unwrap();
        let dir_err =
            verify_gallery_output(&theme_dir).expect_err("directory named *.png must be rejected");
        assert!(
            dir_err.contains("regular file"),
            "unexpected error for directory entry: {dir_err}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            fs::remove_dir(&first_png).unwrap();
            let outside = tmp.path().join("outside.png");
            fs::write(&outside, b"png").unwrap();
            symlink(&outside, &first_png).unwrap();
            let symlink_err =
                verify_gallery_output(&theme_dir).expect_err("symlinked *.png must be rejected");
            assert!(
                symlink_err.contains("regular file"),
                "unexpected error for symlink entry: {symlink_err}"
            );
        }
    }

    #[test]
    fn check_trusted_root_dir_meta_rejects_nonzero_uid_and_write_bits() {
        let p = Path::new("/var/lib/ucc/deployments");
        assert!(check_trusted_root_dir_meta(p, 0, 0o700).is_ok());
        assert!(check_trusted_root_dir_meta(p, 0, 0o755).is_ok());
        assert!(check_trusted_root_dir_meta(p, 0, 0o040755).is_ok());

        let uid_err =
            check_trusted_root_dir_meta(p, 1000, 0o700).expect_err("non-zero UID must be rejected");
        assert!(uid_err.contains("uid=1000"), "unexpected error: {uid_err}");

        let group_write_err = check_trusted_root_dir_meta(p, 0, 0o720)
            .expect_err("group-writable mode (0o020) must be rejected");
        assert!(
            group_write_err.contains("mode=0720"),
            "unexpected error: {group_write_err}"
        );

        let other_write_err = check_trusted_root_dir_meta(p, 0, 0o702)
            .expect_err("world-writable mode (0o002) must be rejected");
        assert!(
            other_write_err.contains("mode=0702"),
            "unexpected error: {other_write_err}"
        );

        let both_write_err = check_trusted_root_dir_meta(p, 0, 0o777)
            .expect_err("0o022 write bits must be rejected");
        assert!(
            both_write_err.contains("mode=0777"),
            "unexpected error: {both_write_err}"
        );
    }
    #[test]
    fn r4_01_parse_junit_xml_rejects_truncated_and_suite_level_errors() {
        let tmp = tempfile::tempdir().unwrap();

        let truncated = tmp.path().join("truncated.xml");
        fs::write(
            &truncated,
            r#"<testsuite name="ucc" tests="5"><testcase name="ok"/>"#,
        )
        .unwrap();
        let err = parse_junit_xml(&truncated).expect_err("truncated testsuite must fail");
        assert!(err.contains("Truncated"), "unexpected error: {err}");

        let suite_err = tmp.path().join("suite_err.xml");
        fs::write(
            &suite_err,
            r#"<testsuite name="ucc" tests="1" errors="1" failures="0"><testcase name="ok"/></testsuite>"#,
        )
        .unwrap();
        let err = parse_junit_xml(&suite_err).expect_err("suite-level error must fail");
        assert!(
            err.contains("suite-level failures/errors"),
            "unexpected error: {err}"
        );

        let suite_fail = tmp.path().join("suite_fail.xml");
        fs::write(
            &suite_fail,
            r#"<testsuite name="ucc" tests="1" failures="1"><testcase name="ok"/></testsuite>"#,
        )
        .unwrap();
        let err = parse_junit_xml(&suite_fail).expect_err("suite-level failure must fail");
        assert!(
            err.contains("suite-level failures/errors"),
            "unexpected error: {err}"
        );

        let valid = tmp.path().join("valid.xml");
        fs::write(
            &valid,
            r#"<testsuites><testsuite name="ucc" tests="1" failures="0" errors="0"><testcase name="ok"/></testsuite></testsuites>"#,
        )
        .unwrap();
        let summary = parse_junit_xml(&valid).expect("valid closed junit must pass");
        assert_eq!(summary.total, 1);
        assert!(summary.failed_names.is_empty());
    }

    #[test]
    fn r4_p2_01_parse_junit_xml_rejects_multisuite_masked_suite_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xml = r#"<testsuites>
  <testsuite name="gui" tests="1" failures="1" errors="0">
    <testcase name="test_gui_audit"><failure message="visual diff"/></testcase>
  </testsuite>
  <testsuite name="core" tests="1" failures="0" errors="1">
    <testcase name="test_power_policy"/>
  </testsuite>
</testsuites>"#;
        let path = tmp.path().join("multisuite.xml");
        fs::write(&path, xml).expect("write multisuite xml");

        let err = parse_junit_xml(&path)
            .expect_err("multi-suite XML with unattributed suite-level error must fail closed");
        assert!(
            err.contains("suite-level failures/errors"),
            "unexpected error: {err}"
        );

        let verify_err = verify_junit_report(&path, true)
            .expect_err("verify_junit_report(allow_gui_audit_failure=true) must also reject");
        assert!(
            verify_err.contains("suite-level failures/errors"),
            "unexpected verify error: {verify_err}"
        );
    }

    #[test]
    fn round37_parse_pkgbuild_epoch_uses_bash_comment_rules() {
        assert_eq!(
            parse_pkgbuild_epoch("epoch=2 # valid comment\n").unwrap(),
            "2"
        );
        assert_eq!(
            parse_pkgbuild_epoch("epoch='3'\t# tab comment\n").unwrap(),
            "3"
        );
        let err = parse_pkgbuild_epoch("epoch=1#notacomment\n")
            .expect_err("mid-word # is not a Bash comment and must be rejected");
        assert!(err.contains("Invalid epoch="), "unexpected error: {err}");
        // R5-52-P3-1: leading whitespace after `epoch=` is a Bash command invocation, not an assignment
        let err_ws = parse_pkgbuild_epoch("epoch= 2\n")
            .expect_err("leading space after epoch= must be rejected");
        assert!(
            err_ws.contains("Invalid epoch="),
            "unexpected error: {err_ws}"
        );
        let err_tab = parse_pkgbuild_epoch("epoch=\t\"3\"\n")
            .expect_err("leading tab after epoch= must be rejected");
        assert!(
            err_tab.contains("Invalid epoch="),
            "unexpected error: {err_tab}"
        );
    }

    #[test]
    fn round44_verify_cyclonedx_sbom_rejects_whitespace_only_purl_body() {
        let sbom = r#"{
            "bomFormat": "CycloneDX",
            "specVersion": "1.5",
            "metadata": { "component": { "name": "ucc-rusted" } },
            "components": [
                { "type": "library", "name": "demo", "purl": "pkg:   " }
            ]
        }"#;
        let err = verify_cyclonedx_sbom_json(sbom).unwrap_err();
        assert!(
            err.contains("Invalid SBOM component purl"),
            "expected invalid purl error, got: {err}"
        );
    }

    #[test]
    fn round46_parse_import_offline_args_rejects_empty_paths() {
        let cases: &[(&[&str], &str)] = &[
            (&["", "out", "--capabilities", "caps.json"], "<data-dir>"),
            (&["in", "", "--capabilities", "caps.json"], "<output-dir>"),
            (&["--", "", "out"], "<data-dir>"),
            (&["in", "out", "--capabilities", ""], "--capabilities"),
            (
                &["in", "out", "--capabilities", "c.json", "--settings", ""],
                "--settings",
            ),
            (
                &["in", "out", "--capabilities", "c.json", "--tcc-dir", ""],
                "--tcc-dir",
            ),
            (
                &["in", "out", "--capabilities", "c.json", "--tcc-archive", ""],
                "--tcc-archive",
            ),
        ];
        for (argv, expected_label) in cases {
            let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
            let err = parse_import_offline_args(&owned)
                .expect_err(&format!("expected empty path error for {argv:?}"));
            assert!(
                err.contains(expected_label) && err.contains("must not be empty"),
                "unexpected error for {argv:?}: {err}"
            );
        }
    }

    #[test]
    fn round56_json_scanner_rejects_signed_hex_escapes() {
        let mut s1 = JsonScanner::new("\"\\u+041\"");
        assert!(s1.parse_string().is_err(), "\\u+041 must be rejected");
        let mut s2 = JsonScanner::new("\"\\uD83D\\u+C00\"");
        let err2 = s2
            .parse_string()
            .expect_err("signed low-surrogate \\uD83D\\u+C00 must be rejected");
        assert!(
            err2.contains("Invalid unicode escape"),
            "R8-57-P2-3: signed low-surrogate must fail hex validation (not surrogate range), got: {err2}"
        );
        let mut s3 = JsonScanner::new("\"\\u0041\"");
        assert_eq!(s3.parse_string().ok().as_deref(), Some("A"));
        let mut s4 = JsonScanner::new("\"\\uD83D\\uDE00\"");
        assert_eq!(s4.parse_string().ok().as_deref(), Some("\u{1F600}"));
    }

    #[test]
    fn r7_01_install_disables_runtime_enabled_legacy_units_with_runtime_flag() {
        use std::sync::Mutex;

        struct RuntimeDisableRunner {
            calls: Mutex<Vec<(String, Vec<String>)>>,
            enabled_map: BTreeMap<String, String>,
        }
        impl CommandRunner for RuntimeDisableRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((program.to_string(), args.to_vec()));
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput {
                        status: 1,
                        stdout: String::new(),
                        stderr: "not installed".to_string(),
                    });
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-active") {
                    let unit = args.get(1).map(String::as_str).unwrap_or("");
                    if NEW_UNITS.contains(&unit) {
                        return Ok(CmdOutput::ok("active\n"));
                    }
                    let enabled = self
                        .enabled_map
                        .get(unit)
                        .map(String::as_str)
                        .unwrap_or("not-found");
                    return Ok(CmdOutput::ok(if enabled == "not-found" {
                        "inactive\n"
                    } else {
                        "active\n"
                    }));
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-enabled")
                {
                    let unit = args.get(1).map(String::as_str).unwrap_or("");
                    let state = self
                        .enabled_map
                        .get(unit)
                        .map(String::as_str)
                        .unwrap_or("not-found");
                    return Ok(CmdOutput::ok(format!("{state}\n")));
                }
                if program == "busctl" {
                    return Ok(CmdOutput::ok("b true\n"));
                }
                if program == "ucc-cli" {
                    return Ok(CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        fs::create_dir_all(&sysroot).unwrap();
        let bundle = tmp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
        let pkg_bytes = b"dummy-pkg";
        let caps_bytes = b"{}";
        fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
        fs::write(
            bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": crate::sha256_hex(pkg_bytes),
                "capabilitiesSha256": crate::sha256_hex(caps_bytes),
                "inputs": [],
            }))
            .unwrap(),
        )
        .unwrap();

        let mut enabled_map = BTreeMap::new();
        enabled_map.insert("tccd-sleep.service".to_string(), "enabled".to_string());
        enabled_map.insert("tccd.service".to_string(), "enabled-runtime".to_string());
        enabled_map.insert("tuxedo-power.service".to_string(), "not-found".to_string());

        let runner = RuntimeDisableRunner {
            calls: Mutex::new(Vec::new()),
            enabled_map,
        };
        let mut mgr = DeploymentManager::new(&bundle, &sysroot, &runner);
        mgr.install()
            .expect("install with enabled-runtime unit must succeed");

        let calls = runner.calls.lock().unwrap();
        let has_call = |prog: &str, expected: &[&str]| {
            calls.iter().any(|(p, a)| {
                p == prog
                    && a.len() == expected.len()
                    && a.iter().zip(expected).all(|(x, y)| x == y)
            })
        };
        assert!(
            has_call("systemctl", &["disable", "tccd-sleep.service"]),
            "persistent enabled legacy unit must use `systemctl disable`: {calls:?}"
        );
        assert!(
            has_call("systemctl", &["disable", "--runtime", "tccd.service"]),
            "enabled-runtime legacy unit must use `systemctl disable --runtime`: {calls:?}"
        );
        assert!(
            !has_call(
                "systemctl",
                &["disable", "tccd-sleep.service", "tccd.service"]
            ),
            "enabled-runtime unit must not be disabled without --runtime: {calls:?}"
        );
    }

    #[test]
    fn r7_01_deployment_flock_blocks_concurrent_install_and_rollback() {
        use std::sync::Mutex;

        struct NoopRunner {
            calls: Mutex<Vec<(String, Vec<String>)>>,
        }
        impl CommandRunner for NoopRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((program.to_string(), args.to_vec()));
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput::fail(1, "not installed"));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        let deployments_root = sysroot.join("var/lib/ucc/deployments");
        fs::create_dir_all(&deployments_root).unwrap();
        let bundle = tmp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
        let pkg_bytes = b"dummy-pkg";
        let caps_bytes = b"{}";
        fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
        fs::write(
            bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": crate::sha256_hex(pkg_bytes),
                "capabilitiesSha256": crate::sha256_hex(caps_bytes),
                "inputs": [],
            }))
            .unwrap(),
        )
        .unwrap();

        // Hold the deployment lock in a separate guard, simulating another active process.
        let held_lock = acquire_dir_lock(&deployments_root, "deployment").unwrap();

        let runner = NoopRunner {
            calls: Mutex::new(Vec::new()),
        };
        let mut mgr = DeploymentManager::new(&bundle, &sysroot, &runner);
        let install_err = mgr
            .install()
            .expect_err("concurrent install must fail while deployment lock is held");
        assert!(
            install_err.contains("already in progress"),
            "unexpected error: {install_err}"
        );
        assert!(
            runner.calls.lock().unwrap().is_empty(),
            "blocked concurrent install must not run pacman or systemctl"
        );

        // Prepare a fake backup state and verify rollback() is also blocked while lock is held.
        let backup = deployments_root.join("20260101T000000Z-deadbeef");
        fs::create_dir_all(&backup).unwrap();
        fs::write(
            backup.join("state.json"),
            serde_json::to_string_pretty(&DeploymentState {
                phase: "installed".to_string(),
                package: PACKAGE_NAME.to_string(),
                manifest: json!({}),
                package_installed: true,
                package_install_started: true,
                services_touched: true,
                units: BTreeMap::new(),
            })
            .unwrap(),
        )
        .unwrap();
        let mut rb_mgr = DeploymentManager::from_backup(&backup, &sysroot, &runner).unwrap();
        let rb_err = rb_mgr
            .rollback()
            .expect_err("concurrent rollback must fail while deployment lock is held");
        assert!(
            rb_err.contains("already in progress"),
            "unexpected rollback error: {rb_err}"
        );
        assert!(
            runner.calls.lock().unwrap().is_empty(),
            "blocked concurrent rollback must not invoke pacman -R"
        );

        // Dropping the held lock allows rollback to proceed cleanly.
        drop(held_lock);
        rb_mgr
            .rollback()
            .expect("rollback must succeed after deployment lock is released");
    }

    #[test]
    fn r7_02_rollback_preserves_preexisting_masked_runtime_units() {
        use std::sync::Mutex;

        struct RbRunner {
            calls: Mutex<Vec<(String, Vec<String>)>>,
        }
        impl CommandRunner for RbRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((program.to_string(), args.to_vec()));
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput::fail(1, "not installed"));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        // Case 1: tccd.service was masked-runtime, tccd-sleep.service was enabled.
        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        let backup = sysroot.join("var/lib/ucc/deployments/20260101T000000Z-aaaaaaaa");
        fs::create_dir_all(&backup).unwrap();
        let mut units = BTreeMap::new();
        units.insert(
            "tccd.service".to_string(),
            UnitSnapshot {
                active: "inactive".to_string(),
                enabled: "masked-runtime".to_string(),
            },
        );
        units.insert(
            "tccd-sleep.service".to_string(),
            UnitSnapshot {
                active: "active".to_string(),
                enabled: "enabled".to_string(),
            },
        );
        fs::write(
            backup.join("state.json"),
            serde_json::to_string_pretty(&DeploymentState {
                phase: "installed".to_string(),
                package: PACKAGE_NAME.to_string(),
                manifest: json!({}),
                package_installed: false,
                package_install_started: false,
                services_touched: true,
                units,
            })
            .unwrap(),
        )
        .unwrap();

        let runner = RbRunner {
            calls: Mutex::new(Vec::new()),
        };
        let mut mgr = DeploymentManager::from_backup(&backup, &sysroot, &runner).unwrap();
        mgr.rollback().unwrap();
        let calls = runner.calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|(p, a)| p == "systemctl"
                    && a == &["unmask", "--runtime", "tccd-sleep.service"]),
            "non-masked unit must still be unmasked: {calls:?}"
        );
        assert!(
            !calls.iter().any(|(p, a)| p == "systemctl"
                && a.iter().any(|x| x == "unmask")
                && a.iter().any(|x| x == "tccd.service")),
            "pre-existing masked-runtime tccd.service must NOT be unmasked: {calls:?}"
        );

        // Case 2: Both tccd.service and tccd-sleep.service were masked-runtime -> no unmask call at all.
        let backup2 = sysroot.join("var/lib/ucc/deployments/20260101T000001Z-bbbbbbbb");
        fs::create_dir_all(&backup2).unwrap();
        let mut units2 = BTreeMap::new();
        for u in ["tccd.service", "tccd-sleep.service"] {
            units2.insert(
                u.to_string(),
                UnitSnapshot {
                    active: "inactive".to_string(),
                    enabled: "masked-runtime".to_string(),
                },
            );
        }
        fs::write(
            backup2.join("state.json"),
            serde_json::to_string_pretty(&DeploymentState {
                phase: "installed".to_string(),
                package: PACKAGE_NAME.to_string(),
                manifest: json!({}),
                package_installed: false,
                package_install_started: false,
                services_touched: true,
                units: units2,
            })
            .unwrap(),
        )
        .unwrap();
        let runner2 = RbRunner {
            calls: Mutex::new(Vec::new()),
        };
        let mut mgr2 = DeploymentManager::from_backup(&backup2, &sysroot, &runner2).unwrap();
        mgr2.rollback().unwrap();
        let calls2 = runner2.calls.lock().unwrap();
        assert!(
            !calls2
                .iter()
                .any(|(p, a)| p == "systemctl" && a.first().map(String::as_str) == Some("unmask")),
            "must not run systemctl unmask when both units were already masked-runtime: {calls2:?}"
        );
    }

    #[test]
    fn r7_03_install_skips_disable_for_static_disabled_transient_and_linked_runtime_units() {
        use std::sync::Mutex;

        struct FilterRunner {
            calls: Mutex<Vec<(String, Vec<String>)>>,
            enabled_map: BTreeMap<String, String>,
        }
        impl CommandRunner for FilterRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((program.to_string(), args.to_vec()));
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput::fail(1, "not installed"));
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-active") {
                    return Ok(CmdOutput::ok("active\n"));
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-enabled")
                {
                    let unit = args.get(1).map(String::as_str).unwrap_or("");
                    let state = self
                        .enabled_map
                        .get(unit)
                        .map(String::as_str)
                        .unwrap_or("not-found");
                    return Ok(CmdOutput::ok(format!("{state}\n")));
                }
                if program == "busctl" {
                    return Ok(CmdOutput::ok("b true\n"));
                }
                if program == "ucc-cli" {
                    return Ok(CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        for skip_state in ["linked-runtime", "transient", "static", "disabled"] {
            let tmp = tempfile::tempdir().unwrap();
            let sysroot = tmp.path().join("sysroot");
            fs::create_dir_all(&sysroot).unwrap();
            let bundle = tmp.path().join("bundle");
            fs::create_dir_all(&bundle).unwrap();
            let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
            let pkg_bytes = b"dummy-pkg";
            let caps_bytes = b"{}";
            fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
            fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
            fs::write(
                bundle.join("deployment.json"),
                serde_json::to_string_pretty(&json!({
                    "package": pkg_name,
                    "packageSha256": crate::sha256_hex(pkg_bytes),
                    "capabilitiesSha256": crate::sha256_hex(caps_bytes),
                    "inputs": [],
                }))
                .unwrap(),
            )
            .unwrap();

            let mut enabled_map = BTreeMap::new();
            enabled_map.insert("tccd-sleep.service".to_string(), skip_state.to_string());
            enabled_map.insert("tccd.service".to_string(), "enabled".to_string());
            enabled_map.insert("tuxedo-power.service".to_string(), skip_state.to_string());

            let runner = FilterRunner {
                calls: Mutex::new(Vec::new()),
                enabled_map,
            };
            let mut mgr = DeploymentManager::new(&bundle, &sysroot, &runner);
            mgr.install().unwrap();

            let calls = runner.calls.lock().unwrap();
            let disable_calls: Vec<&Vec<String>> = calls
                .iter()
                .filter(|(p, a)| {
                    p == "systemctl" && a.first().map(String::as_str) == Some("disable")
                })
                .map(|(_, a)| a)
                .collect();
            assert_eq!(
                disable_calls,
                vec![&vec!["disable".to_string(), "tccd.service".to_string()]],
                "unit in state `{skip_state}` must not be passed to systemctl disable: {disable_calls:?}"
            );
        }
    }

    #[test]
    fn r7_04_create_unique_temp_dir_retries_on_already_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("retired-ucc-settings");
        let existing_collision = tmp.path().join(".collision-0");
        fs::create_dir(&existing_collision).unwrap();
        fs::write(existing_collision.join("preexisting"), b"untouched").unwrap();
        let fresh_candidate = tmp.path().join(".collision-1");

        let mut attempt = 0usize;
        let created = create_unique_temp_dir_with(&target, |_| {
            let p = if attempt == 0 {
                existing_collision.clone()
            } else {
                fresh_candidate.clone()
            };
            attempt += 1;
            p
        })
        .expect("should retry past AlreadyExists and create a fresh temp dir");

        assert_eq!(created, fresh_candidate);
        assert_eq!(attempt, 2);
        assert!(created.is_dir());
        assert!(
            existing_collision.join("preexisting").exists(),
            "pre-existing colliding directory must not be reused or modified"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&created).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn r10_04_delegated_atomic_helpers_preserve_mode_and_hash() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.txt");
        let dst_priv = tmp.path().join("priv.txt");
        let dst_hash = tmp.path().join("hashed.txt");
        write_private_file(&src, "hello world\n", 0o600).unwrap();
        copy_private_regular_file(&src, &dst_priv).unwrap();
        let digest = copy_private_regular_file_with_sha256(&src, &dst_hash).unwrap();
        assert_eq!(fs::read_to_string(&dst_priv).unwrap(), "hello world\n");
        assert_eq!(fs::read_to_string(&dst_hash).unwrap(), "hello world\n");
        assert_eq!(digest, crate::sha256_hex(b"hello world\n"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [&src, &dst_priv, &dst_hash] {
                let mode = fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }
    }

    #[test]
    fn r7_01_install_whitelist_skips_all_non_disableable_states_and_keeps_stopping_active() {
        use std::sync::Mutex;

        struct WhitelistRunner {
            calls: Mutex<Vec<(String, Vec<String>)>>,
            enabled_map: BTreeMap<String, String>,
        }
        impl CommandRunner for WhitelistRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((program.to_string(), args.to_vec()));
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput::fail(1, "not installed"));
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-active") {
                    return Ok(CmdOutput::ok("active\n"));
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-enabled")
                {
                    let unit = args.get(1).map(String::as_str).unwrap_or("");
                    let state = self
                        .enabled_map
                        .get(unit)
                        .map(String::as_str)
                        .unwrap_or("not-found");
                    return Ok(CmdOutput::ok(format!("{state}\n")));
                }
                if program == "busctl" {
                    return Ok(CmdOutput::ok("b true\n"));
                }
                if program == "ucc-cli" {
                    return Ok(CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        let non_disableable_states = [
            "not-found",
            "",
            "generated",
            "bad",
            "linked",
            "masked",
            "masked-runtime",
            "alias",
            "static",
            "disabled",
            "transient",
            "linked-runtime",
        ];

        for skip_state in non_disableable_states {
            let tmp = tempfile::tempdir().unwrap();
            let sysroot = tmp.path().join("sysroot");
            fs::create_dir_all(&sysroot).unwrap();
            let bundle = tmp.path().join("bundle");
            fs::create_dir_all(&bundle).unwrap();
            let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
            let pkg_bytes = b"dummy-pkg";
            let caps_bytes = b"{}";
            fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
            fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
            fs::write(
                bundle.join("deployment.json"),
                serde_json::to_string_pretty(&json!({
                    "package": pkg_name,
                    "packageSha256": crate::sha256_hex(pkg_bytes),
                    "capabilitiesSha256": crate::sha256_hex(caps_bytes),
                    "inputs": [],
                }))
                .unwrap(),
            )
            .unwrap();

            let mut enabled_map = BTreeMap::new();
            enabled_map.insert("tccd-sleep.service".to_string(), skip_state.to_string());
            enabled_map.insert("tccd.service".to_string(), "enabled".to_string());
            enabled_map.insert(
                "tuxedo-power.service".to_string(),
                "enabled-runtime".to_string(),
            );

            let runner = WhitelistRunner {
                calls: Mutex::new(Vec::new()),
                enabled_map,
            };
            let mut mgr = DeploymentManager::new(&bundle, &sysroot, &runner);
            mgr.install().unwrap();

            let calls = runner.calls.lock().unwrap();
            assert!(
                calls.iter().any(|(p, a)| {
                    p == "systemctl"
                        && a == &vec!["stop".to_string(), "tccd-sleep.service".to_string()]
                }),
                "active unit in state `{skip_state}` must still be stopped: {calls:?}"
            );
            let disable_calls: Vec<&Vec<String>> = calls
                .iter()
                .filter(|(p, a)| {
                    p == "systemctl" && a.first().map(String::as_str) == Some("disable")
                })
                .map(|(_, a)| a)
                .collect();
            assert_eq!(
                disable_calls,
                vec![
                    &vec!["disable".to_string(), "tccd.service".to_string()],
                    &vec![
                        "disable".to_string(),
                        "--runtime".to_string(),
                        "tuxedo-power.service".to_string(),
                    ],
                ],
                "unit in state `{skip_state}` must not be passed to systemctl disable: {disable_calls:?}"
            );
        }
    }

    #[test]
    fn r7_02_two_from_backup_managers_racing_rollback_never_double_rollback() {
        use std::sync::Mutex;

        struct RbRunner {
            calls: Mutex<Vec<(String, Vec<String>)>>,
        }
        impl CommandRunner for RbRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((program.to_string(), args.to_vec()));
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput::ok("ucc-rusted 1.2.0-1\n"));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        let deployments = sysroot.join("var/lib/ucc/deployments");
        let backup = deployments.join("20260401T000000Z-deadbeef");
        fs::create_dir_all(&backup).unwrap();

        let mut units = BTreeMap::new();
        units.insert(
            "tccd.service".to_string(),
            UnitSnapshot {
                active: "active".to_string(),
                enabled: "enabled".to_string(),
            },
        );
        fs::write(
            backup.join("state.json"),
            serde_json::to_string_pretty(&DeploymentState {
                phase: "installed".to_string(),
                package: "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst".to_string(),
                manifest: json!({}),
                package_installed: true,
                package_install_started: true,
                services_touched: true,
                units,
            })
            .unwrap(),
        )
        .unwrap();

        let runner1 = RbRunner {
            calls: Mutex::new(Vec::new()),
        };
        let runner2 = RbRunner {
            calls: Mutex::new(Vec::new()),
        };
        // Both managers load state.json before either starts rolling back.
        let mut mgr1 = DeploymentManager::from_backup(&backup, &sysroot, &runner1).unwrap();
        let mut mgr2 = DeploymentManager::from_backup(&backup, &sysroot, &runner2).unwrap();

        mgr1.rollback().unwrap();
        assert!(
            !runner1.calls.lock().unwrap().is_empty(),
            "first rollback should execute rollback commands"
        );

        mgr2.rollback().unwrap();
        assert!(
            runner2.calls.lock().unwrap().is_empty(),
            "second concurrent rollback must reload state.json under lock and be a no-op: {:?}",
            runner2.calls.lock().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn r7_03_stage_etc_directory_gets_explicit_0755_mode() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let etc_dir = stage.join("etc");
        let etc_ucc = stage.join("etc/ucc");
        fs::create_dir_all(&etc_ucc).unwrap();
        // Simulate a restrictive umask leaving stage/etc as 0700.
        set_path_mode(&etc_dir, 0o700).unwrap();
        assert_eq!(
            fs::symlink_metadata(&etc_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        set_path_mode(&stage.join("etc"), 0o755).unwrap();
        set_path_mode(&etc_ucc, 0o755).unwrap();
        assert_eq!(
            fs::symlink_metadata(&etc_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::symlink_metadata(&etc_ucc).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn r10_02_parse_pkgbuild_epoch_ignores_heredoc_closing_brace_inside_function() {
        let pkgbuild = concat!(
            "pkgname=ucc-rusted\n",
            "epoch=2\n",
            "build() {\n",
            "  cat <<'EOF'\n",
            "}\n",
            "EOF\n",
            "  epoch=99\n",
            "}\n",
        );
        assert_eq!(parse_pkgbuild_epoch(pkgbuild).unwrap(), "2");
    }

    #[test]
    fn r10_03_read_workspace_release_version_delegates_to_workspace_package_version() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("Cargo.toml"),
            concat!(
                "[workspace.metadata]\n",
                "note = \"\"\"\n",
                "[workspace.package]\n",
                "version = \"9.9.9\"\n",
                "\"\"\"\n",
                "[workspace.package]\n",
                "version = \"1.2.3-rc.1\"\n",
            ),
        )
        .unwrap();
        assert_eq!(
            read_workspace_release_version(tmp.path()).unwrap(),
            "1.2.3-rc.1"
        );
    }

    #[test]
    fn r10_05_ensure_dir_with_mode_handles_already_exists_and_rejects_non_dir_or_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let existing_dir = tmp.path().join("existing");
        fs::create_dir(&existing_dir).unwrap();
        ensure_dir_with_mode(&existing_dir, 0o700, false, "Deployments directory")
            .expect("AlreadyExists on a real directory must succeed");

        let regular_file = tmp.path().join("not-a-dir");
        fs::write(&regular_file, b"file").unwrap();
        let err_file = ensure_dir_with_mode(&regular_file, 0o700, false, "Deployments directory")
            .expect_err("AlreadyExists on a regular file must fail");
        assert!(err_file.contains("is not a real directory"));

        #[cfg(unix)]
        {
            let target_dir = tmp.path().join("real-target");
            fs::create_dir(&target_dir).unwrap();
            let symlink_path = tmp.path().join("sym-dir");
            std::os::unix::fs::symlink(&target_dir, &symlink_path).unwrap();
            let err_sym =
                ensure_dir_with_mode(&symlink_path, 0o700, false, "Deployments directory")
                    .expect_err("AlreadyExists on a symlink must fail");
            assert!(err_sym.contains("is not a real directory"));
        }

        // Also verify ensure_deployments_root succeeds idempotently when already created.
        let sysroot = tmp.path().join("sysroot");
        fs::create_dir_all(&sysroot).unwrap();
        let dep_root = sysroot.join("var/lib/ucc/deployments");
        ensure_deployments_root(&sysroot, &dep_root).unwrap();
        ensure_deployments_root(&sysroot, &dep_root).unwrap();
    }
    #[test]
    fn r7_01_reinstall_same_second_after_rollback_uses_monotonic_suffix() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct ReinstallRunner {
            installed: AtomicBool,
        }
        impl CommandRunner for ReinstallRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                if program == "pacman" {
                    match args.first().map(String::as_str) {
                        Some("-Q") => {
                            if self.installed.load(Ordering::SeqCst) {
                                return Ok(CmdOutput::ok("ucc-rusted 1.2.0-1\n"));
                            }
                            return Ok(CmdOutput::fail(1, "not installed"));
                        }
                        Some("-U") => {
                            self.installed.store(true, Ordering::SeqCst);
                            return Ok(CmdOutput::ok(""));
                        }
                        Some("-R") => {
                            self.installed.store(false, Ordering::SeqCst);
                            return Ok(CmdOutput::ok(""));
                        }
                        _ => {}
                    }
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-active") {
                    return Ok(CmdOutput::ok("active\n"));
                }
                if program == "systemctl" && args.first().map(String::as_str) == Some("is-enabled")
                {
                    return Ok(CmdOutput::ok("not-found\n"));
                }
                if program == "busctl" {
                    return Ok(CmdOutput::ok("b true\n"));
                }
                if program == "ucc-cli" {
                    return Ok(CmdOutput::ok(r#"{"current_mode":"ac","manual_mode":"ac"}"#));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        fs::create_dir_all(&sysroot).unwrap();
        let bundle = tmp.path().join("bundle");
        fs::create_dir_all(&bundle).unwrap();
        let pkg_name = "ucc-rusted-1.2.0-1-x86_64.pkg.tar.zst";
        let pkg_bytes = b"dummy-pkg-r7-01";
        let caps_bytes = b"{}";
        fs::write(bundle.join(pkg_name), pkg_bytes).unwrap();
        fs::write(bundle.join("capabilities.json"), caps_bytes).unwrap();
        fs::write(
            bundle.join("deployment.json"),
            serde_json::to_string_pretty(&json!({
                "package": pkg_name,
                "packageSha256": crate::sha256_hex(pkg_bytes),
                "capabilitiesSha256": crate::sha256_hex(caps_bytes),
                "inputs": [],
            }))
            .unwrap(),
        )
        .unwrap();

        let runner = ReinstallRunner {
            installed: AtomicBool::new(false),
        };
        let mut mgr1 = DeploymentManager::new(&bundle, &sysroot, &runner);
        let backup1 = mgr1.install().unwrap();
        mgr1.rollback().unwrap();

        let mut mgr2 = DeploymentManager::new(&bundle, &sysroot, &runner);
        let backup2 = mgr2.install().unwrap();
        assert_ne!(
            backup1, backup2,
            "reinstall must create a distinct backup dir"
        );
        assert!(backup1.is_dir() && backup2.is_dir());

        let name2 = backup2.file_name().unwrap().to_string_lossy().to_string();
        let suffixed_backup = if name2.ends_with("-1") {
            backup2
        } else {
            // In the rare event the wall clock ticked across a second boundary between
            // backup1 and backup2, one more rollback + install runs within the same second.
            mgr2.rollback().unwrap();
            let mut mgr3 = DeploymentManager::new(&bundle, &sysroot, &runner);
            let backup3 = mgr3.install().unwrap();
            assert_ne!(backup2, backup3);
            let name3 = backup3.file_name().unwrap().to_string_lossy().to_string();
            assert!(
                name3.ends_with("-1"),
                "expected monotonic -1 suffix on same-second reinstall, got {name3}"
            );
            backup3
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&suffixed_backup)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700, "suffixed backup dir must keep 0700 mode");
        }
    }

    #[cfg(unix)]
    #[test]
    fn r10_02_rollback_rejects_dangling_symlinks_in_etc_ucc_and_retired_settings() {
        struct RbRunner;
        impl CommandRunner for RbRunner {
            fn run_with_env(
                &self,
                program: &str,
                args: &[String],
                _envs: &[(&str, &str)],
            ) -> Result<CmdOutput, String> {
                if program == "pacman" && args.first().map(String::as_str) == Some("-Q") {
                    return Ok(CmdOutput::fail(1, "not installed"));
                }
                Ok(CmdOutput::ok(""))
            }
        }

        let make_backup = |tmp: &Path, label: &str| -> (PathBuf, PathBuf) {
            let sysroot = tmp.join(format!("sysroot-{label}"));
            let backup = sysroot.join("var/lib/ucc/deployments/20260401T000000Z-deadbeef");
            fs::create_dir_all(&backup).unwrap();
            fs::create_dir_all(sysroot.join("etc")).unwrap();
            fs::write(
                backup.join("state.json"),
                serde_json::to_string_pretty(&DeploymentState {
                    phase: "installed".to_string(),
                    package: PACKAGE_NAME.to_string(),
                    manifest: json!({}),
                    package_installed: true,
                    package_install_started: true,
                    services_touched: false,
                    units: BTreeMap::new(),
                })
                .unwrap(),
            )
            .unwrap();
            (sysroot, backup)
        };

        let tmp = tempfile::tempdir().unwrap();

        // Case 1: dangling symlink at /etc/ucc
        let (sysroot1, backup1) = make_backup(tmp.path(), "etc-ucc");
        std::os::unix::fs::symlink(
            tmp.path().join("nonexistent-etc-target"),
            sysroot1.join("etc/ucc"),
        )
        .unwrap();
        let mut mgr1 = DeploymentManager::from_backup(&backup1, &sysroot1, &RbRunner).unwrap();
        let err1 = mgr1
            .rollback()
            .expect_err("dangling symlink at /etc/ucc must be rejected");
        assert!(
            err1.contains("symlink"),
            "expected symlink error for /etc/ucc, got: {err1}"
        );

        // Case 2: real /etc/ucc dir + dangling symlink at backup/retired-ucc-settings
        let (sysroot2, backup2) = make_backup(tmp.path(), "retired");
        let etc_ucc2 = sysroot2.join("etc/ucc");
        fs::create_dir_all(&etc_ucc2).unwrap();
        fs::write(etc_ucc2.join("settings.json"), "{}").unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("nonexistent-retired-target"),
            backup2.join("retired-ucc-settings"),
        )
        .unwrap();
        let mut mgr2 = DeploymentManager::from_backup(&backup2, &sysroot2, &RbRunner).unwrap();
        let err2 = mgr2
            .rollback()
            .expect_err("dangling symlink at retired-ucc-settings must be rejected");
        assert!(
            err2.contains("symlink"),
            "expected symlink error for retired-ucc-settings, got: {err2}"
        );
        assert!(
            etc_ucc2.join("settings.json").is_file(),
            "/etc/ucc must remain untouched when retired-ucc-settings is a symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn r10_05_open_regular_file_nofollow_reports_symlink_refusal_on_unix() {
        let tmp = tempfile::tempdir().unwrap();
        let real_file = tmp.path().join("real.txt");
        fs::write(&real_file, b"payload").unwrap();

        let live_link = tmp.path().join("live.link");
        std::os::unix::fs::symlink(&real_file, &live_link).unwrap();
        let err = open_regular_file_nofollow(&live_link, "opening test", "copy")
            .expect_err("symlink must be refused");
        assert_eq!(
            err,
            format!("Refusing to copy symlink {}", live_link.display())
        );

        let dangling_link = tmp.path().join("dangling.link");
        std::os::unix::fs::symlink(tmp.path().join("missing.txt"), &dangling_link).unwrap();
        let err_dangling = open_regular_file_nofollow(&dangling_link, "opening test", "hash")
            .expect_err("dangling symlink must be refused");
        assert_eq!(
            err_dangling,
            format!("Refusing to hash symlink {}", dangling_link.display())
        );
    }

    #[cfg(unix)]
    #[test]
    fn r7_03_desktop_transition_restore_rejects_symlinked_intermediate_source_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let canonical_tmp = fs::canonicalize(tmp.path()).unwrap();
        let home = canonical_tmp.join("home");
        let state_dir = canonical_tmp.join("state");
        let orig_parent = canonical_tmp.join("orig-parent");
        let orig_source = orig_parent.join("desktop-src");
        let alt_parent = canonical_tmp.join("alt-parent");
        let alt_source = alt_parent.join("desktop-src");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&orig_source).unwrap();
        fs::create_dir_all(&alt_source).unwrap();
        fs::write(orig_source.join("launch.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        fs::write(alt_source.join("launch.sh"), "#!/bin/sh\nexit 0\n").unwrap();

        fs::write(
            state_dir.join("state.json"),
            serde_json::to_string_pretty(&DesktopTransitionState {
                source: orig_source.display().to_string(),
                phase: "quiesced".to_string(),
                files: BTreeMap::new(),
                old_units: vec!["tuxedo-power-tray.service".to_string()],
            })
            .unwrap(),
        )
        .unwrap();

        // Replace intermediate directory `orig-parent` with a symlink to `alt-parent`
        // so `orig_source` itself is still a real directory under the symlinked parent.
        fs::remove_dir_all(&orig_parent).unwrap();
        std::os::unix::fs::symlink(&alt_parent, &orig_parent).unwrap();

        let runner = MockRunner::default();
        let transition = DesktopTransition::new(&state_dir, &home, &runner);
        let err = transition
            .restore()
            .expect_err("symlinked intermediate directory in state.source must be rejected");
        assert!(
            err.contains("symlinked ancestor") || err.contains("non-canonical"),
            "unexpected error: {err}"
        );
        let calls = runner.calls.borrow();
        assert!(
            !calls.iter().any(|(prog, args)| {
                matches!(prog.as_str(), "bash" | "sh")
                    || args.iter().any(|a| a.contains("launch.sh"))
            }),
            "launch.sh must not be executed when intermediate dir is symlinked: {calls:?}"
        );
    }

    #[test]
    fn r7_01_deployments_root_0755_is_tightened_and_rejected_by_private_root_check() {
        let p = Path::new("/var/lib/ucc/deployments");
        assert!(check_private_root_dir_meta(p, 0, 0o700).is_ok());
        assert!(check_private_root_dir_meta(p, 0, 0o040700).is_ok());

        let err_755 = check_private_root_dir_meta(p, 0, 0o755)
            .expect_err("0o755 deployments_root must be rejected fail-closed");
        assert!(err_755.contains("mode=0755"), "unexpected error: {err_755}");
        assert!(check_private_root_dir_meta(p, 0, 0o750).is_err());
        assert!(check_private_root_dir_meta(p, 0, 0o705).is_err());
        assert!(check_private_root_dir_meta(p, 0, 0o720).is_err());
        assert!(check_private_root_dir_meta(p, 1000, 0o700).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let sysroot = tmp.path().join("sysroot");
            let dep_root = sysroot.join("var/lib/ucc/deployments");
            fs::create_dir_all(&dep_root).unwrap();
            set_path_mode(&dep_root, 0o755).unwrap();
            assert_eq!(
                fs::symlink_metadata(&dep_root)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );

            ensure_deployments_root(&sysroot, &dep_root).unwrap();
            let tightened = fs::symlink_metadata(&dep_root)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                tightened, 0o700,
                "pre-existing 0o755 deployments_root must be tightened to 0o700, got {tightened:04o}"
            );
        }
    }

    #[test]
    fn r10_01_desktop_transition_activate_and_restore_fail_immediately_when_locked() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let state_dir = tmp.path().join("state");
        let source = tmp.path().join("source");
        let prefs = tmp.path().join("prefs.json");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(&prefs, "{}").unwrap();
        fs::write(
            state_dir.join("state.json"),
            serde_json::to_string_pretty(&DesktopTransitionState {
                source: source.display().to_string(),
                phase: "quiesced".to_string(),
                files: BTreeMap::new(),
                old_units: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();

        let held_lock = acquire_dir_lock(&state_dir, "desktop transition").unwrap();

        let runner = MockRunner::default();
        let transition = DesktopTransition::new(&state_dir, &home, &runner);

        let act_err = transition
            .activate(&prefs)
            .expect_err("activate must fail immediately while state_dir lock is held");
        assert!(
            act_err.contains("already in progress"),
            "unexpected activate error: {act_err}"
        );
        assert!(
            runner.calls.borrow().is_empty(),
            "locked activate must not invoke CommandRunner: {:?}",
            runner.calls.borrow()
        );

        let restore_err = transition
            .restore()
            .expect_err("restore must fail immediately while state_dir lock is held");
        assert!(
            restore_err.contains("already in progress"),
            "unexpected restore error: {restore_err}"
        );
        assert!(
            runner.calls.borrow().is_empty(),
            "locked restore must not invoke CommandRunner: {:?}",
            runner.calls.borrow()
        );

        drop(held_lock);
    }

    #[test]
    fn r10_02_parse_pkgbuild_epoch_handles_leading_spaces_semicolon_and_multiline_tail() {
        assert_eq!(parse_pkgbuild_epoch("  epoch=2\n").unwrap(), "2");
        assert_eq!(parse_pkgbuild_epoch("\t epoch='4'\n").unwrap(), "4");
        assert_eq!(parse_pkgbuild_epoch("epoch=2; pkgrel=1\n").unwrap(), "2");
        assert_eq!(parse_pkgbuild_epoch("pkgrel=1; epoch=5\n").unwrap(), "5");
        assert_eq!(
            parse_pkgbuild_epoch("pkgdesc=\"a\nb\"; epoch=2\n").unwrap(),
            "2"
        );
        assert_eq!(
            parse_pkgbuild_epoch("pkgdesc='line1\nline2'; epoch=\"3\" # tail\n").unwrap(),
            "3"
        );
    }

    #[test]
    fn r10_06_parse_junit_xml_handles_close_tag_whitespace_and_entities() {
        let tmp = tempfile::tempdir().unwrap();
        let xml_path = tmp.path().join("entities.xml");
        fs::write(
            &xml_path,
            concat!(
                "<testsuites>",
                "<testsuite name=\"s\" failures=\"1\">",
                "<testcase name=\"foo &amp; bar\"><failure message=\"boom\"/></testcase >",
                "<testcase name=\"ok &lt;1&gt; &quot;q&quot; &apos;a&apos;\"></testcase\t\n>",
                "</testsuite >",
                "</testsuites >",
            ),
        )
        .unwrap();

        let summary = parse_junit_xml(&xml_path).expect("valid XML 1.0 close tags must parse");
        assert_eq!(summary.total, 2);
        assert_eq!(summary.failed_names, vec!["foo & bar".to_string()]);

        assert_eq!(
            extract_xml_attr(
                r#"<testcase name="a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos; &amp;lt;"/>"#,
                "name"
            ),
            Some("a & b <c> \"d\" 'e' &lt;".to_string())
        );
    }

    #[test]
    fn r7_01_parse_junit_xml_handles_processing_instructions() {
        let tmp = tempfile::tempdir().unwrap();

        let close_in_pi = tmp.path().join("close_in_pi.xml");
        fs::write(
            &close_in_pi,
            r#"<testsuite><testcase name="real_fail"><?pi </testcase> ?><failure/></testcase></testsuite>"#,
        )
        .unwrap();
        let summary =
            parse_junit_xml(&close_in_pi).expect("PI containing </testcase> must be skipped");
        assert_eq!(summary.total, 1);
        assert_eq!(summary.failed_names, vec!["real_fail".to_string()]);

        let failure_in_pi = tmp.path().join("failure_in_pi.xml");
        fs::write(
            &failure_in_pi,
            r#"<testsuite><testcase name="ok"><?pi <failure/> ?></testcase></testsuite>"#,
        )
        .unwrap();
        let summary =
            parse_junit_xml(&failure_in_pi).expect("PI containing <failure/> must be skipped");
        assert_eq!(summary.total, 1);
        assert!(summary.failed_names.is_empty());

        let suite_in_pi = tmp.path().join("suite_in_pi.xml");
        fs::write(
            &suite_in_pi,
            r#"<?pi <testsuite><testcase name="ghost"/></testsuite> ?><not-junit/>"#,
        )
        .unwrap();
        let err = parse_junit_xml(&suite_in_pi)
            .expect_err("PI containing <testsuite> must not satisfy root check");
        assert!(
            err.contains("Missing <testsuite> or <testsuites> root element"),
            "unexpected error: {err}"
        );

        let unterminated_pi = tmp.path().join("unterminated_pi.xml");
        fs::write(&unterminated_pi, r#"<?xml version="1.0""#).unwrap();
        let err = parse_junit_xml(&unterminated_pi)
            .expect_err("unterminated XML processing instruction must fail closed");
        assert!(
            err.contains("Unterminated XML processing instruction in"),
            "unexpected error: {err}"
        );

        let unterminated_in_tc = tmp.path().join("unterminated_in_tc.xml");
        fs::write(
            &unterminated_in_tc,
            r#"<testsuite><testcase name="x"><?pi unterminated</testcase></testsuite>"#,
        )
        .unwrap();
        let err = parse_junit_xml(&unterminated_in_tc)
            .expect_err("unterminated PI inside testcase must fail closed");
        assert!(
            err.contains("Unterminated XML processing instruction in"),
            "unexpected error: {err}"
        );
        assert!(!has_child_tag("<?pi <failure/>", "failure"));
    }

    #[test]
    fn r7_02_decode_xml_entities_supports_numeric_char_refs() {
        let tmp = tempfile::tempdir().unwrap();

        let zero_failures = tmp.path().join("numeric_failures.xml");
        fs::write(
            &zero_failures,
            r#"<testsuite failures="&#48;"><testcase name="ok"/></testsuite>"#,
        )
        .unwrap();
        let summary = parse_junit_xml(&zero_failures)
            .expect("numeric character reference in failures attribute must parse");
        assert_eq!(summary.total, 1);
        assert!(summary.failed_names.is_empty());

        let gui_audit = tmp.path().join("numeric_name.xml");
        fs::write(
            &gui_audit,
            r#"<testsuite failures="&#49;"><testcase name="test&#95;gui&#x5f;audit"><failure/></testcase></testsuite>"#,
        )
        .unwrap();
        let summary = verify_junit_report(&gui_audit, true)
            .expect("decoded test_gui_audit failure must be allowed when enabled");
        assert_eq!(summary.total, 1);
        assert_eq!(summary.failed_names, vec!["test_gui_audit".to_string()]);

        assert_eq!(decode_xml_entities("&#48;&#95;&#x5f;&#X5F;"), "0___");
        assert_eq!(decode_xml_entities("&#38;lt;"), "&lt;");
        for malformed in [
            "&#;",
            "&#x;",
            "&#X;",
            "&#+48;",
            "&#x+5f;",
            "&#48abc;",
            "&#48",
            "&#xD800;",
            "&#x110000;",
            "&#999999999999;",
        ] {
            assert_eq!(
                decode_xml_entities(malformed),
                malformed,
                "malformed numeric ref {malformed:?} must not be decoded"
            );
        }
    }

    #[test]
    fn r10_02_parse_pkgbuild_epoch_respects_command_vs_assignment_continuations() {
        assert_eq!(parse_pkgbuild_epoch("echo \\\n  epoch=99\n").unwrap(), "0");
        assert_eq!(
            parse_pkgbuild_epoch("echo \\\n  arg; epoch=2\n").unwrap(),
            "2"
        );
        assert_eq!(parse_pkgbuild_epoch("true && \\\nepoch=4\n").unwrap(), "4");
        assert_eq!(
            parse_pkgbuild_epoch("pkgname=ucc; \\\nepoch=5\n").unwrap(),
            "5"
        );
        assert_eq!(parse_pkgbuild_epoch("pkgrel=1 \\\nepoch=6\n").unwrap(), "6");
        assert_eq!(parse_pkgbuild_epoch("export \\\nepoch=7\n").unwrap(), "7");
        assert_eq!(
            parse_pkgbuild_epoch("build() \\\n{\n  epoch=8\n}\n").unwrap(),
            "0"
        );
    }

    #[test]
    fn r11_r7_01_parse_pkgbuild_epoch_rejects_unsupported_assignment_forms() {
        for bad in ["epoch+=1\n", "epoch[0]=1\n", "epoch[0]+=2\n"] {
            let err = parse_pkgbuild_epoch(bad)
                .expect_err("unsupported epoch assignment form must fail closed");
            assert!(
                err.contains("Unsupported epoch assignment in PKGBUILD"),
                "unexpected error for {bad:?}: {err}"
            );
        }
        assert_eq!(
            parse_pkgbuild_epoch("declare \\\n  -i epoch=3\n").unwrap(),
            "3"
        );
    }
}
