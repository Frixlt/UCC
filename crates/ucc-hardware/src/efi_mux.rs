// SPDX-License-Identifier: GPL-3.0-or-later

//! Uniwill/AMI EFI variable Display MUX interface (`OemMagicVariable`).
//!
//! AMI BIOS `N.1.33MRO62` exposes two distinct pre-boot MUX transition paths:
//! 1. NVIDIA DDS / `TpvSmm` (`MXDM` / SMI `0xB8` -> `TpvSetup` -> `TpvDxe`), which omits `PchSetup`
//!    and issues a hardcoded `outb(0x06, 0xCF9)` secondary reset.
//! 2. Uniwill OEM Control (`OemMagicVariable` offset `0x62` -> `OemDisplayModeDxe`), which updates
//!    `Setup`, `SaSetup`, and `PchSetup` together and executes `outb(0x0E, 0xCF9)` (`FULL_RST`)
//!    without triggering `TpvDxe`.

use crate::sysfs::SysfsRoot;
use crate::uwcc::MuxBootMode;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// Relative path under `sys_root` to the Uniwill `OemMagicVariable` efivarfs entry.
pub const UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH: &str =
    "sys/firmware/efi/efivars/OemMagicVariable-9f33f85c-13ca-4fd1-9c4a-96217722c593";

/// Expected total size in bytes (`4`-byte EFI attributes header + `0xB4` payload).
pub const UNIWILL_OEM_MAGIC_EFIVAR_LEN: usize = 184;

/// Expected EFI variable attributes (`EFI_VARIABLE_NON_VOLATILE | BOOTSERVICE_ACCESS | RUNTIME_ACCESS`).
pub const UNIWILL_OEM_MAGIC_EFIVAR_ATTRS: [u8; 4] = [0x07, 0x00, 0x00, 0x00];

/// Byte offset inside the `efivarfs` representation (`4`-byte header + `0x62` payload offset).
pub const UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET: usize = 0x66;

/// Result of attempting to stage a Display MUX boot mode via `OemMagicVariable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UniwillOemMuxWriteOutcome {
    /// Updated `OemMagicVariable` offset `0x62` and verified readback.
    Written,
    /// `OemMagicVariable` already held the requested target mode.
    Unchanged,
    /// Variable absent, layout/cross-check mismatch, or unsupported mode; fall back to kernel ioctl.
    NotApplicable,
}

/// Returns `true` when `oem_mode` agrees with ACPI/uwcc `boot_mode` (including AMI's
/// `MsHybrid (3)` / `Dynamic (4)` equivalence in `OemDisplayModeDxe` / `TpvDxe`).
pub fn oem_mux_mode_matches_boot_mode(oem_mode: MuxBootMode, boot_mode: MuxBootMode) -> bool {
    oem_mode == boot_mode
        || matches!(
            (oem_mode, boot_mode),
            (MuxBootMode::MsHybrid, MuxBootMode::Dynamic)
                | (MuxBootMode::Dynamic, MuxBootMode::MsHybrid)
        )
}

fn efivar_sysfs_root(sys_root: &Path) -> SysfsRoot {
    if sys_root == Path::new("/") {
        SysfsRoot::production()
    } else {
        SysfsRoot::custom(sys_root)
    }
}

fn resolve_efivar_path_in_root(root: &SysfsRoot) -> io::Result<PathBuf> {
    let target = Path::new("/").join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    root.resolve(&target).map_err(io::Error::from)
}

#[cfg(target_os = "linux")]
fn verify_efivar_fd_containment(root: &SysfsRoot, file: &std::fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let proc_link = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    if root.is_production() {
        let efivars_dir = Path::new("/sys/firmware/efi/efivars");
        if !proc_link.starts_with(efivars_dir) || proc_link == efivars_dir {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "efivar descriptor escaped /sys/firmware/efi/efivars",
            ));
        }
    } else {
        if let Ok(meta) = std::fs::symlink_metadata(root.root_path()) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "efivar sys_root is a symlink",
                ));
            }
        }
        let canon_root = root.canonical_root();
        if !proc_link.starts_with(canon_root) || proc_link == canon_root {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "efivar descriptor escaped canonical sys_root",
            ));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_efivar_fd_containment(_root: &SysfsRoot, _file: &std::fs::File) -> io::Result<()> {
    Ok(())
}

fn open_read_nofollow(root: &SysfsRoot, path: &Path) -> io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK efivar reader
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "efivar path is not a regular file",
        ));
    }
    verify_efivar_fd_containment(root, &file)?;
    Ok(file)
}

fn open_write_nofollow(root: &SysfsRoot, path: &Path) -> io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    #[allow(clippy::disallowed_methods)] // O_NOFOLLOW|O_CLOEXEC|O_NONBLOCK efivar writer
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "efivar path is not a regular file",
        ));
    }
    verify_efivar_fd_containment(root, &file)?;
    Ok(file)
}

struct ReadOemMagicVariable {
    buf: [u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN],
    mode: MuxBootMode,
    #[cfg(target_os = "linux")]
    dev_ino: (u64, u64),
}

fn read_uniwill_oem_magic_bytes_with_root(
    root: &SysfsRoot,
) -> io::Result<Option<ReadOemMagicVariable>> {
    let path = resolve_efivar_path_in_root(root)?;
    let mut file = match open_read_nofollow(root, &path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    #[cfg(target_os = "linux")]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt;
        let meta = file.metadata()?;
        (meta.dev(), meta.ino())
    };

    let mut raw = Vec::with_capacity(UNIWILL_OEM_MAGIC_EFIVAR_LEN + 1);
    crate::traits::read_to_end_bounded_eintr(
        &mut file,
        &mut raw,
        UNIWILL_OEM_MAGIC_EFIVAR_LEN,
        crate::traits::DEFAULT_MAX_EINTR_RETRIES,
    )?;
    if raw.len() != UNIWILL_OEM_MAGIC_EFIVAR_LEN {
        return Ok(None);
    }

    let mut buf = [0u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
    buf.copy_from_slice(&raw);
    if buf[..4] != UNIWILL_OEM_MAGIC_EFIVAR_ATTRS {
        return Ok(None);
    }

    let mode = MuxBootMode::from_raw(u32::from(buf[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET]));
    if mode == MuxBootMode::Unknown {
        return Ok(None);
    }

    Ok(Some(ReadOemMagicVariable {
        buf,
        mode,
        #[cfg(target_os = "linux")]
        dev_ino,
    }))
}

/// Reads the staged/current Display MUX mode from `OemMagicVariable` using a caller-owned [`SysfsRoot`].
pub fn read_uniwill_oem_mux_mode_with_root(root: &SysfsRoot) -> Option<MuxBootMode> {
    read_uniwill_oem_magic_bytes_with_root(root)
        .ok()
        .flatten()
        .map(|entry| entry.mode)
}

/// Reads the staged/current Display MUX mode from `OemMagicVariable` when valid.
pub fn read_uniwill_oem_mux_mode(sys_root: &Path) -> Option<MuxBootMode> {
    let root = efivar_sysfs_root(sys_root);
    read_uniwill_oem_mux_mode_with_root(&root)
}

#[cfg(target_os = "linux")]
mod immutable_guard {
    use super::open_read_nofollow;
    use crate::sysfs::SysfsRoot;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    const FS_IMMUTABLE_FL: libc::c_int = 0x0000_0010;

    fn fs_ioc_getflags() -> libc::Ioctl {
        nix::request_code_read!(b'f', 1, std::mem::size_of::<libc::c_long>()) as libc::Ioctl
    }

    fn fs_ioc_setflags() -> libc::Ioctl {
        nix::request_code_write!(b'f', 2, std::mem::size_of::<libc::c_long>()) as libc::Ioctl
    }

    fn is_unsupported_flag_ioctl(err: &io::Error) -> bool {
        matches!(
            err.raw_os_error(),
            Some(libc::ENOTTY) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL)
        )
    }

    pub(super) struct ImmutableFlagGuard {
        file: Option<std::fs::File>,
        dev: u64,
        ino: u64,
        original_flags: libc::c_int,
        need_restore: bool,
    }

    impl ImmutableFlagGuard {
        pub(super) fn dev(&self) -> u64 {
            self.dev
        }

        pub(super) fn ino(&self) -> u64 {
            self.ino
        }

        pub(super) fn clear_if_set(
            root: &SysfsRoot,
            path: &Path,
            expected_dev_ino: (u64, u64),
        ) -> io::Result<Self> {
            let file = open_read_nofollow(root, path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "efivar path is not a regular file",
                ));
            }
            let dev = meta.dev();
            let ino = meta.ino();
            if (dev, ino) != expected_dev_ino {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "efivar inode changed between read verification and immutable flag check",
                ));
            }
            const MAX_EINTR_RETRIES: usize = 16;
            let mut flags: libc::c_int = 0;
            for attempt in 0..=MAX_EINTR_RETRIES {
                // SAFETY: `FS_IOC_GETFLAGS` takes `int __user *` (`*mut c_int`) on an open regular-file descriptor.
                let rc = unsafe { libc::ioctl(file.as_raw_fd(), fs_ioc_getflags(), &mut flags) };
                if rc == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted && attempt < MAX_EINTR_RETRIES {
                    continue;
                }
                if is_unsupported_flag_ioctl(&err) {
                    return Ok(Self {
                        file: None,
                        dev,
                        ino,
                        original_flags: 0,
                        need_restore: false,
                    });
                }
                return Err(err);
            }

            if (flags & FS_IMMUTABLE_FL) == 0 {
                return Ok(Self {
                    file: None,
                    dev,
                    ino,
                    original_flags: flags,
                    need_restore: false,
                });
            }

            let cleared = flags & !FS_IMMUTABLE_FL;
            for attempt in 0..=MAX_EINTR_RETRIES {
                // SAFETY: `FS_IOC_SETFLAGS` takes `int __user *` (`*const c_int`) to update inode flags.
                let set_rc = unsafe { libc::ioctl(file.as_raw_fd(), fs_ioc_setflags(), &cleared) };
                if set_rc == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted && attempt < MAX_EINTR_RETRIES {
                    continue;
                }
                return Err(err);
            }

            Ok(Self {
                file: Some(file),
                dev,
                ino,
                original_flags: flags,
                need_restore: true,
            })
        }

        pub(super) fn restore(&mut self) -> io::Result<()> {
            if !self.need_restore {
                return Ok(());
            }
            let Some(file) = self.file.as_ref() else {
                self.need_restore = false;
                return Ok(());
            };
            const MAX_EINTR_RETRIES: usize = 16;
            for attempt in 0..=MAX_EINTR_RETRIES {
                // SAFETY: `FS_IOC_SETFLAGS` takes `int __user *` (`*const c_int`) to restore prior inode flags.
                let rc = unsafe {
                    libc::ioctl(file.as_raw_fd(), fs_ioc_setflags(), &self.original_flags)
                };
                if rc == 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted && attempt < MAX_EINTR_RETRIES {
                    continue;
                }
                return Err(err);
            }
            self.need_restore = false;
            self.file = None;
            Ok(())
        }
    }

    impl Drop for ImmutableFlagGuard {
        fn drop(&mut self) {
            if self.need_restore {
                if let Err(err) = self.restore() {
                    tracing::error!(
                        %err,
                        dev = self.dev,
                        ino = self.ino,
                        original_flags = self.original_flags,
                        "efi_mux: failed to restore FS_IMMUTABLE_FL in ImmutableFlagGuard::drop"
                    );
                }
            }
        }
    }
}

/// Attempts to write `target` into `OemMagicVariable` offset `0x62` after fail-closed cross-checks,
/// recording the write audit entry in `root.journal()`.
pub fn try_write_uniwill_oem_mux_mode_with_root(
    root: &SysfsRoot,
    target: MuxBootMode,
    current_boot_mode: Option<MuxBootMode>,
    pending_boot_mode: Option<MuxBootMode>,
) -> io::Result<UniwillOemMuxWriteOutcome> {
    let Some(target_raw) = target.to_raw() else {
        return Ok(UniwillOemMuxWriteOutcome::NotApplicable);
    };
    let Some(entry) = read_uniwill_oem_magic_bytes_with_root(root)? else {
        return Ok(UniwillOemMuxWriteOutcome::NotApplicable);
    };
    let orig_buf = entry.buf;
    let mut buf = entry.buf;
    let current_oem_mode = entry.mode;
    let Some(boot_mode) = current_boot_mode else {
        return Ok(UniwillOemMuxWriteOutcome::NotApplicable);
    };

    let cross_checked = oem_mux_mode_matches_boot_mode(current_oem_mode, boot_mode)
        || pending_boot_mode
            .is_some_and(|pending| oem_mux_mode_matches_boot_mode(current_oem_mode, pending));
    if !cross_checked {
        return Ok(UniwillOemMuxWriteOutcome::NotApplicable);
    }

    if current_oem_mode == target {
        return Ok(UniwillOemMuxWriteOutcome::Unchanged);
    }

    buf[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = target_raw as u8;
    let path = resolve_efivar_path_in_root(root)?;

    #[cfg(target_os = "linux")]
    let mut flag_guard =
        immutable_guard::ImmutableFlagGuard::clear_if_set(root, &path, entry.dev_ino)?;

    let write_buf = |payload: &[u8]| -> io::Result<()> {
        let mut file = open_write_nofollow(root, &path)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            let write_meta = file.metadata()?;
            if (write_meta.dev(), write_meta.ino()) != (flag_guard.dev(), flag_guard.ino()) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "efivar inode changed between immutable flag check and write open",
                ));
            }
        }
        let written =
            crate::traits::retry_eintr_bounded(crate::traits::DEFAULT_MAX_EINTR_RETRIES, || {
                file.write(payload)
            })?;
        if written != UNIWILL_OEM_MAGIC_EFIVAR_LEN {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!(
                    "short OemMagicVariable write: wrote {written} of {UNIWILL_OEM_MAGIC_EFIVAR_LEN} bytes"
                ),
            ));
        }
        Ok(())
    };

    let write_res = write_buf(&buf);

    root.journal().record(
        &path,
        format!("mux_boot_mode={target_raw}"),
        write_res.is_ok(),
    );
    write_res?;

    if read_uniwill_oem_mux_mode_with_root(root) != Some(target) {
        let rollback_res = write_buf(&orig_buf);
        root.journal().record(
            &path,
            "mux_boot_mode=rollback_on_readback_mismatch",
            rollback_res.is_ok(),
        );
        if let Err(err) = rollback_res {
            tracing::warn!(
                error = %err,
                "failed to roll back OemMagicVariable after readback mismatch"
            );
        }
        #[cfg(target_os = "linux")]
        if let Err(err) = flag_guard.restore() {
            tracing::warn!(
                error = %err,
                "failed to restore immutable flag on OemMagicVariable after readback mismatch"
            );
        }
        return Err(io::Error::other("OemMagicVariable readback mismatch"));
    }

    #[cfg(target_os = "linux")]
    if let Err(err) = flag_guard.restore() {
        tracing::warn!(
            error = %err,
            "OemMagicVariable was written and verified, but restoring immutable flag failed"
        );
    }

    Ok(UniwillOemMuxWriteOutcome::Written)
}

/// Attempts to write `target` into `OemMagicVariable` offset `0x62` after fail-closed cross-checks.
///
/// Note: This convenience wrapper constructs a temporary [`SysfsRoot`], so its `SysfsWriteJournal`
/// is dropped on return. Call [`try_write_uniwill_oem_mux_mode_with_root`] with a shared
/// [`SysfsRoot`] to retain the write audit record in its journal.
pub fn try_write_uniwill_oem_mux_mode(
    sys_root: &Path,
    target: MuxBootMode,
    current_boot_mode: Option<MuxBootMode>,
    pending_boot_mode: Option<MuxBootMode>,
) -> io::Result<UniwillOemMuxWriteOutcome> {
    let root = efivar_sysfs_root(sys_root);
    try_write_uniwill_oem_mux_mode_with_root(&root, target, current_boot_mode, pending_boot_mode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_mock_efivar(root: &Path, bytes: &[u8]) -> std::path::PathBuf {
        let path = root.join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, bytes).expect("write efivar");
        path
    }

    fn make_valid_efivar_bytes(mode_byte: u8) -> [u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN] {
        let mut buf = [0xAAu8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
        buf[..4].copy_from_slice(&UNIWILL_OEM_MAGIC_EFIVAR_ATTRS);
        buf[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET] = mode_byte;
        buf
    }

    #[test]
    fn read_and_write_uniwill_oem_mux_mode_succeeds() {
        let tmp = TempDir::new().expect("tempdir");
        let path = write_mock_efivar(tmp.path(), &make_valid_efivar_bytes(3));

        assert_eq!(
            read_uniwill_oem_mux_mode(tmp.path()),
            Some(MuxBootMode::MsHybrid)
        );

        let unchanged = try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::MsHybrid,
            Some(MuxBootMode::MsHybrid),
            None,
        )
        .expect("unchanged write");
        assert_eq!(unchanged, UniwillOemMuxWriteOutcome::Unchanged);

        let written = try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::MsHybrid),
            None,
        )
        .expect("write dgpu_only");
        assert_eq!(written, UniwillOemMuxWriteOutcome::Written);

        let updated = fs::read(&path).expect("readback");
        assert_eq!(updated.len(), UNIWILL_OEM_MAGIC_EFIVAR_LEN);
        assert_eq!(updated[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET], 2);
        // Unrelated payload bytes stay intact.
        assert_eq!(updated[0x10], 0xAA);
        assert_eq!(updated[0xB7], 0xAA);
    }

    #[test]
    fn rejects_wrong_len_attrs_mismatch_and_symlink() {
        let tmp = TempDir::new().expect("tempdir");

        // Wrong length
        write_mock_efivar(tmp.path(), &[0u8; 64]);
        assert_eq!(read_uniwill_oem_mux_mode(tmp.path()), None);

        // Wrong EFI attributes
        let mut bad_attrs = make_valid_efivar_bytes(3);
        bad_attrs[0] = 0x03;
        write_mock_efivar(tmp.path(), &bad_attrs);
        assert_eq!(read_uniwill_oem_mux_mode(tmp.path()), None);

        // Layout cross-check mismatch with current boot mode returns NotApplicable
        write_mock_efivar(tmp.path(), &make_valid_efivar_bytes(3));
        let outcome = try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::DgpuOnly),
            None,
        )
        .expect("mismatch outcome");
        assert_eq!(outcome, UniwillOemMuxWriteOutcome::NotApplicable);

        // Matches previously staged pending mode
        let staged_again = try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::IgpuOnly,
            Some(MuxBootMode::DgpuOnly),
            Some(MuxBootMode::MsHybrid),
        )
        .expect("pending match write");
        assert_eq!(staged_again, UniwillOemMuxWriteOutcome::Written);

        // Dynamic/MsHybrid equivalence
        write_mock_efivar(tmp.path(), &make_valid_efivar_bytes(4));
        let alias = try_write_uniwill_oem_mux_mode(
            tmp.path(),
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::MsHybrid),
            None,
        )
        .expect("dynamic/mshybrid alias write");
        assert_eq!(alias, UniwillOemMuxWriteOutcome::Written);

        // Symlink rejection via O_NOFOLLOW
        #[cfg(unix)]
        {
            let target = tmp.path().join("real_efivar");
            fs::write(&target, make_valid_efivar_bytes(3)).expect("write target");
            let var_path = tmp.path().join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
            fs::remove_file(&var_path).expect("remove regular");
            std::os::unix::fs::symlink(&target, &var_path).expect("symlink");
            assert_eq!(read_uniwill_oem_mux_mode(tmp.path()), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_intermediate_efivars_symlink_escape() {
        let tmp = TempDir::new().expect("tempdir");
        let sys_root = tmp.path().join("sys_root");
        let outside_dir = tmp.path().join("outside_efivars");
        fs::create_dir_all(&outside_dir).expect("mkdir outside");
        let efi_dir = sys_root.join("sys/firmware/efi");
        fs::create_dir_all(&efi_dir).expect("mkdir efi");

        let outside_var = outside_dir.join("OemMagicVariable-9f33f85c-13ca-4fd1-9c4a-96217722c593");
        let original = make_valid_efivar_bytes(3);
        fs::write(&outside_var, original).expect("write outside efivar");

        std::os::unix::fs::symlink(&outside_dir, efi_dir.join("efivars")).expect("symlink efivars");

        assert_eq!(read_uniwill_oem_mux_mode(&sys_root), None);
        let write_res = try_write_uniwill_oem_mux_mode(
            &sys_root,
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::MsHybrid),
            None,
        );
        assert!(
            write_res.is_err(),
            "try_write_uniwill_oem_mux_mode must return Err on intermediate symlink escape: {write_res:?}"
        );
        assert_eq!(
            fs::read(&outside_var).expect("read outside efivar"),
            original,
            "outside efivar file must remain unmodified"
        );
    }

    #[test]
    fn write_with_root_persists_entry_in_sysfs_write_journal() {
        let tmp = TempDir::new().expect("tempdir");
        let path = write_mock_efivar(tmp.path(), &make_valid_efivar_bytes(3));
        let root = SysfsRoot::custom(tmp.path());
        assert_eq!(root.journal().count(), 0);

        let outcome = try_write_uniwill_oem_mux_mode_with_root(
            &root,
            MuxBootMode::DgpuOnly,
            Some(MuxBootMode::MsHybrid),
            None,
        )
        .expect("write with caller-owned SysfsRoot");
        assert_eq!(outcome, UniwillOemMuxWriteOutcome::Written);

        let entries = root.journal().entries();
        assert_eq!(
            entries.len(),
            1,
            "journal must retain the efivar write entry"
        );
        assert!(entries[0].success);
        assert_eq!(entries[0].payload, "mux_boot_mode=2");
        assert_eq!(
            entries[0]
                .path
                .canonicalize()
                .expect("canonicalize journaled efivar path"),
            path.canonicalize().expect("canonicalize mock efivar path")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn w5_16_clear_if_set_rejects_mismatched_dev_ino_before_ioctl() {
        let tmp = TempDir::new().expect("tempdir");
        let path = write_mock_efivar(tmp.path(), &make_valid_efivar_bytes(3));
        let root = SysfsRoot::custom(tmp.path());

        let entry = read_uniwill_oem_magic_bytes_with_root(&root)
            .expect("read efivar")
            .expect("valid efivar entry");
        let guard = immutable_guard::ImmutableFlagGuard::clear_if_set(&root, &path, entry.dev_ino)
            .expect("matching dev/ino must succeed");
        assert_eq!((guard.dev(), guard.ino()), entry.dev_ino);
        drop(guard);

        // Replace the file with a different inode at the same path (simulating TOCTOU swap).
        let replacement = tmp.path().join("replacement_efivar");
        fs::write(&replacement, make_valid_efivar_bytes(3)).expect("write replacement");
        fs::rename(&replacement, &path).expect("atomic rename to new inode");

        let err =
            match immutable_guard::ImmutableFlagGuard::clear_if_set(&root, &path, entry.dev_ino) {
                Ok(_) => panic!("clear_if_set must reject swapped inode before FS_IOC_SETFLAGS"),
                Err(err) => err,
            };
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn w5_11_verify_efivar_fd_containment_treats_root_alias_as_production() {
        let tmp = TempDir::new().expect("tempdir");
        let file_path = tmp.path().join("not_an_efivar");
        fs::write(&file_path, b"hello").expect("write temp file");
        let file = std::fs::File::open(&file_path).expect("open temp file");

        let alias_root = SysfsRoot::custom("/.");
        assert!(alias_root.is_production());
        let err = verify_efivar_fd_containment(&alias_root, &file).expect_err(
            "root alias '/.' must enforce production /sys/firmware/efi/efivars containment",
        );
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
