// SPDX-License-Identifier: GPL-3.0-or-later

//! Uniwill/AMI EFI variable Display MUX interface (`OemMagicVariable`).
//!
//! AMI BIOS `N.1.33MRO62` exposes two distinct pre-boot MUX transition paths:
//! 1. NVIDIA DDS / `TpvSmm` (`MXDM` / SMI `0xB8` -> `TpvSetup` -> `TpvDxe`), which omits `PchSetup`
//!    and issues a hardcoded `outb(0x06, 0xCF9)` secondary reset.
//! 2. Uniwill OEM Control (`OemMagicVariable` offset `0x62` -> `OemDisplayModeDxe`), which updates
//!    `Setup`, `SaSetup`, and `PchSetup` together and executes `outb(0x0E, 0xCF9)` (`FULL_RST`)
//!    without triggering `TpvDxe`.

use crate::uwcc::MuxBootMode;
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::Path;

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

fn open_read_nofollow(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);
    opts.open(path)
}

fn open_write_nofollow(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW);
    opts.open(path)
}

fn read_uniwill_oem_magic_bytes(
    sys_root: &Path,
) -> Option<([u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN], MuxBootMode)> {
    let path = sys_root.join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);
    let mut file = open_read_nofollow(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }

    let mut raw = Vec::with_capacity(UNIWILL_OEM_MAGIC_EFIVAR_LEN + 1);
    let max_read = (UNIWILL_OEM_MAGIC_EFIVAR_LEN + 1) as u64;
    (&mut file).take(max_read).read_to_end(&mut raw).ok()?;
    if raw.len() != UNIWILL_OEM_MAGIC_EFIVAR_LEN {
        return None;
    }

    let mut buf = [0u8; UNIWILL_OEM_MAGIC_EFIVAR_LEN];
    buf.copy_from_slice(&raw);
    if buf[..4] != UNIWILL_OEM_MAGIC_EFIVAR_ATTRS {
        return None;
    }

    let mode = MuxBootMode::from_raw(u32::from(buf[UNIWILL_OEM_MAGIC_DISPLAY_MODE_OFFSET]));
    if mode == MuxBootMode::Unknown {
        return None;
    }

    Some((buf, mode))
}

/// Reads the staged/current Display MUX mode from `OemMagicVariable` when valid.
pub fn read_uniwill_oem_mux_mode(sys_root: &Path) -> Option<MuxBootMode> {
    read_uniwill_oem_magic_bytes(sys_root).map(|(_, mode)| mode)
}

#[cfg(target_os = "linux")]
mod immutable_guard {
    use super::open_read_nofollow;
    use std::io;
    use std::os::fd::AsRawFd;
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
        original_flags: libc::c_int,
        need_restore: bool,
    }

    impl ImmutableFlagGuard {
        pub(super) fn clear_if_set(path: &Path) -> io::Result<Self> {
            let file = open_read_nofollow(path)?;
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
                        original_flags: 0,
                        need_restore: false,
                    });
                }
                return Err(err);
            }

            if (flags & FS_IMMUTABLE_FL) == 0 {
                return Ok(Self {
                    file: None,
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
                let _ = self.restore();
            }
        }
    }
}

/// Attempts to write `target` into `OemMagicVariable` offset `0x62` after fail-closed cross-checks.
pub fn try_write_uniwill_oem_mux_mode(
    sys_root: &Path,
    target: MuxBootMode,
    current_boot_mode: Option<MuxBootMode>,
    pending_boot_mode: Option<MuxBootMode>,
) -> io::Result<UniwillOemMuxWriteOutcome> {
    let Some(target_raw) = target.to_raw() else {
        return Ok(UniwillOemMuxWriteOutcome::NotApplicable);
    };
    let Some((mut buf, current_oem_mode)) = read_uniwill_oem_magic_bytes(sys_root) else {
        return Ok(UniwillOemMuxWriteOutcome::NotApplicable);
    };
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
    let path = sys_root.join(UNIWILL_OEM_MAGIC_EFIVAR_REL_PATH);

    #[cfg(target_os = "linux")]
    let mut flag_guard = immutable_guard::ImmutableFlagGuard::clear_if_set(&path)?;

    {
        let mut file = open_write_nofollow(&path)?;
        let written = loop {
            match file.write(&buf) {
                Ok(n) => break n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        };
        if written != UNIWILL_OEM_MAGIC_EFIVAR_LEN {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!(
                    "short OemMagicVariable write: wrote {written} of {UNIWILL_OEM_MAGIC_EFIVAR_LEN} bytes"
                ),
            ));
        }
    }

    #[cfg(target_os = "linux")]
    flag_guard.restore()?;

    if read_uniwill_oem_mux_mode(sys_root) != Some(target) {
        return Err(io::Error::other("OemMagicVariable readback mismatch"));
    }

    Ok(UniwillOemMuxWriteOutcome::Written)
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
}
