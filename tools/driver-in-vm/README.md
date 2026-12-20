# Driver-in-VM Harness (`STAND.DRIVER` / `ADR-16`)

Reproducible clean-room QEMU/KVM harness that compiles and loads the real `uwcc_rs.ko` Linux kernel module inside an isolated Linux guest VM with zero host hardware passthrough.

## Components

- `uwcc_vm_ssdt.asl`: Clean-room ACPI SSDT compiled by `iasl` providing:
  - `\_SB.INOU` (`_HID = "INOU0000"`) with AML RAM-backed virtual EC pages (`0x0400..0x04FF`, `0x0700..0x07FF`, `0x1800..0x181F`), `ECRR`, `ECRW`, `SMRW`, `PWUP`, `PWBT`, `PWDB`.
  - `\_SB.MUX0` exposing `MXDS` and `MXDM`.
  - `\_SB.WMID` (`_HID = "PNP0C14"`) exposing `ABBC0F6F` and `ABBC0F72` event notify `0xD0` + `_WED`.
  - Independent host-side observer port (`SystemIO` `0x0502` wired to QEMU `isa-debugcon`) emitting `UWCC_OBS:<TAG> <ADDR4> <VAL4>` directly from guest kernel ACPICA execution.
- `guest_probe.c`: Guest UAPI test binary compiled against `kernel/uwcc-rs/include/uapi/uwcc.h` exercising `GET_INFO`, `hwmon`, `EC_READ`, `SMRW`, `PWUP` + WMI ring `poll`/`read`, `GPU_POWER`, `MUX_GET`/`MUX_SET`, C03 dead-man positive/negative matrix + timeout latch, `SIGKILL` release restore, ACPI S3 (`mem`) suspend/resume restore, F-14 non-boost/TCC without dead-man (`f14_non_boost_and_tcc_no_deadman`), and UCC-02 foreign-TGID rejection (`deadman_foreign_tgid_rejected`).
- `run_driver_in_vm.py`: Stages `kernel/uwcc-rs` out of tree, compiles `uwcc_rs.ko`, `iasl` SSDT, and `guest_probe`, boots QEMU (`/usr/lib/modules/<kver>/vmlinuz` + minimal initramfs), monitors QMP ACPI `SUSPEND`/`WAKEUP` handshake (issuing `system_wakeup`), verifies `rmmod uwcc_rs`, clean `dmesg`, and the host-captured `isa-debugcon` observer trace.

## Usage

Install matching kernel headers and the compiler's `rust-src` component. Use `--tcg-only` for software emulation without probing KVM.

```bash
python3 tools/driver-in-vm/run_driver_in_vm.py --report-out evidence/artifacts/stand_driver_vm_report.json
```
