// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::uwcc::uapi::MockUwccTransport;

#[test]
fn safe_hw_003_rejects_unsafe_high_temp_curves_and_accepts_safe_curves() {
    let p = RamFanPoint::new;
    // Per-point: 1% at 95 C (< 30% at >= 90 C)
    assert!(RamFanCurve::from_points(&[p(95, 1)], &[p(60, 50)]).is_err());
    assert!(RamFanCurve::from_points(&[p(60, 50)], &[p(95, 1)]).is_err());
    // Per-point: 0% at 80 C and 10% at 115 C
    assert!(RamFanCurve::from_points(&[p(80, 0), p(115, 10)], &[p(60, 50)]).is_err());
    // Per-point: 0% at 80 C even if later point is safe
    assert!(RamFanCurve::from_points(&[p(80, 0), p(90, 50)], &[p(60, 50)]).is_err());
    // Per-point: 29% at 90 C (< 30%)
    assert!(RamFanCurve::from_points(&[p(90, 29)], &[p(60, 50)]).is_err());
    // Effective evaluated duty: highest breakpoint < 90 C with duty < 30%
    assert!(RamFanCurve::from_points(&[p(40, 20)], &[p(60, 50)]).is_err());
    // Effective boundary: 30% at 90 C and 1% at 80 C are safe
    assert!(RamFanCurve::from_points(&[p(80, 1), p(90, 30)], &[p(40, 0), p(60, 30)]).is_ok());
    assert!(RamFanCurve::from_points(&[p(40, 30)], &[p(0, 0), p(60, 50)]).is_ok());
    assert!(RamFanCurve::balanced_default().validate().is_ok());
}

#[test]
fn reset_to_rom_table_fails_closed_on_pre_read_error_or_0xff() {
    struct PreReadFaultTransport {
        inner: MockUwccTransport,
        fault_addr: u16,
        return_err: bool,
    }
    impl UwccTransport for PreReadFaultTransport {
        fn is_available(&self) -> bool {
            self.inner.is_available()
        }
        fn get_info(&self) -> Result<crate::uwcc::uapi::UwccInfo, PlatformError> {
            self.inner.get_info()
        }
        fn ec_read(&self, addr: u16) -> Result<u8, PlatformError> {
            if addr == self.fault_addr {
                return if self.return_err {
                    Err(PlatformError::Io {
                        context: "simulated pre-write EC read error",
                        source: std::io::Error::other("read failed"),
                    })
                } else {
                    Ok(u8::MAX)
                };
            }
            self.inner.ec_read(addr)
        }
        fn ec_write(&self, addr: u16, val: u8) -> Result<(), PlatformError> {
            self.inner.ec_write(addr, val)
        }
        fn smrw(
            &self,
            req: crate::uwcc::uapi::UwccSmrw,
        ) -> Result<crate::uwcc::uapi::UwccSmrw, PlatformError> {
            self.inner.smrw(req)
        }
        fn pwup(&self, enable: bool, level: u32) -> Result<(), PlatformError> {
            self.inner.pwup(enable, level)
        }
        fn poll_event(&self) -> Result<Option<crate::uwcc::uapi::UwccWmiEvent>, PlatformError> {
            self.inner.poll_event()
        }
    }

    for addr in [
        RAMFAN_HANDSHAKE_ADDR_MAGIC0,
        RAMFAN_HANDSHAKE_ADDR_MAGIC1,
        RAMFAN_HANDSHAKE_ADDR_PROFILE,
    ] {
        for return_err in [true, false] {
            let transport = PreReadFaultTransport {
                inner: MockUwccTransport::new(),
                fault_addr: addr,
                return_err,
            };
            let res = RamFanController::reset_to_rom_table(&transport, 2);
            if return_err {
                assert!(
                    matches!(res, Err(PlatformError::Io { .. })),
                    "pre-write read Err at 0x{addr:04X} must return Io error, got {res:?}"
                );
            } else {
                assert!(
                    matches!(res, Err(PlatformError::Unavailable)),
                    "pre-write read 0xFF at 0x{addr:04X} must return Unavailable, got {res:?}"
                );
            }
            assert!(
                transport.inner.journal().is_empty(),
                "pre-write failure at 0x{addr:04X} (err={return_err}) must not write handshake bytes"
            );
        }
    }
}
