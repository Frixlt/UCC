// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * Clean-room ACPI SSDT for Driver-in-VM (STAND.DRIVER / ADR-16 / G-LINUX-VM).
 *
 * Compiled with iasl and passed to QEMU via `-acpitable file=uwcc_vm_ssdt.aml`.
 * Provides a clean-room INOU0000 device backed by ASL RAM buffers (zero host EC
 * passthrough), a MUX0 display MUX device (MXDS/MXDM), a WMID PNP0C14 device
 * (ABBC0F6F / ABBC0F72), and an out-of-band SystemIO 0x0502 observer port
 * captured directly on the host via QEMU `isa-debugcon`.
 */

DefinitionBlock ("", "SSDT", 2, "UWCCVM", "INOUVM01", 0x00000001)
{
    External (\_SB, DeviceObj)

    Scope (\_SB)
    {
        Device (INOU)
        {
            Name (_HID, "INOU0000")
            Name (_UID, 0x00)

            Method (_STA, 0, NotSerialized)
            {
                Return (0x0F)
            }

            /* Independent host-side observer port (QEMU isa-debugcon iobase=0x502) */
            OperationRegion (OBSV, SystemIO, 0x0502, 0x01)
            Field (OBSV, ByteAcc, NoLock, Preserve)
            {
                OBYT, 8
            }

            /* Virtual EC RAM pages: 0x0400..0x04FF, 0x0700..0x07FF, 0x1800..0x181F */
            Name (EC04, Buffer (0x0100) {})
            Name (EC07, Buffer (0x0100) {})
            Name (EC18, Buffer (0x0020) {})

            /* Clean-room 16-byte SMRW test table */
            Name (SMTB, Buffer (0x10)
            {
                0x2D, 0x41, 0x5A, 0x1E, 0x19, 0x14, 0x01, 0x37,
                0x00, 0x55, 0xAA, 0x12, 0x34, 0x56, 0x78, 0x9A
            })

            Name (BTGP, 0x00)
            Name (DBST, 0x00)
            Name (SEED, 0x00)

            Method (INIT, 0, Serialized)
            {
                If (SEED == 0x00)
                {
                    /* EC 0x04xx telemetry & version */
                    EC04 [0x3E] = 0x34 /* 0x043E CPU temp: 52 C */
                    EC04 [0x4F] = 0x2E /* 0x044F GPU temp: 46 C */
                    EC04 [0x54] = 0x86 /* 0x0454 EC_VER_HI */
                    EC04 [0x7D] = 0x00 /* 0x047D EC_VER_LO -> 0x8600 */
                    EC04 [0x64] = 0x0B /* 0x0464 Fan1 RPM HI -> 3000 RPM */
                    EC04 [0x65] = 0xB8 /* 0x0465 Fan1 RPM LO */
                    EC04 [0x6C] = 0x0A /* 0x046C Fan2 RPM HI -> 2800 RPM */
                    EC04 [0x6D] = 0xF0 /* 0x046D Fan2 RPM LO */

                    /* EC 0x07xx project ID & PWM duties */
                    EC07 [0x40] = 0x1A /* 0x0740 PROJECT_ID */
                    EC07 [0x5B] = 0x64 /* 0x075B PWM1 raw: 100 -> 128 hwmon */
                    EC07 [0x5C] = 0x50 /* 0x075C PWM2 raw: 80 -> 102 hwmon */

                    SEED = 0x01
                }
            }

            Method (_INI, 0, Serialized)
            {
                INIT ()
            }

            /* Emit single uppercase hex nibble (Arg0: 0..15) to port 0x502 */
            Method (OBSN, 1, Serialized)
            {
                Local0 = (Arg0 & 0x0F)
                If (Local0 < 0x0A)
                {
                    OBYT = (0x30 + Local0)
                }
                Else
                {
                    OBYT = (0x37 + Local0)
                }
            }

            /* Emit 16-bit integer (Arg0) as 4 hex ASCII chars to port 0x502 */
            Method (OBS4, 1, Serialized)
            {
                OBSN ((Arg0 >> 12) & 0x0F)
                OBSN ((Arg0 >> 8) & 0x0F)
                OBSN ((Arg0 >> 4) & 0x0F)
                OBSN (Arg0 & 0x0F)
            }

            /* Emit "UWCC_OBS:<TAG> <ADDR4> <VAL4>\n" directly to host debugcon */
            Method (OBSR, 3, Serialized)
            {
                OBYT = 0x55 /* 'U' */
                OBYT = 0x57 /* 'W' */
                OBYT = 0x43 /* 'C' */
                OBYT = 0x43 /* 'C' */
                OBYT = 0x5F /* '_' */
                OBYT = 0x4F /* 'O' */
                OBYT = 0x42 /* 'B' */
                OBYT = 0x53 /* 'S' */
                OBYT = 0x3A /* ':' */
                OBYT = (Arg0 & 0xFF)
                OBYT = 0x20 /* ' ' */
                OBS4 (Arg1)
                OBYT = 0x20 /* ' ' */
                OBS4 (Arg2)
                OBYT = 0x0A /* '\n' */
            }

            /* ECRR(Arg0: 16-bit EC XRAM address) -> u8 */
            Method (ECRR, 1, Serialized)
            {
                INIT ()
                If ((Arg0 >= 0x0400) && (Arg0 <= 0x04FF))
                {
                    Local0 = (Arg0 - 0x0400)
                    Return (DerefOf (EC04 [Local0]))
                }
                If ((Arg0 >= 0x0700) && (Arg0 <= 0x07FF))
                {
                    Local0 = (Arg0 - 0x0700)
                    Return (DerefOf (EC07 [Local0]))
                }
                If ((Arg0 >= 0x1800) && (Arg0 <= 0x181F))
                {
                    Local0 = (Arg0 - 0x1800)
                    Return (DerefOf (EC18 [Local0]))
                }
                Return (0xFF)
            }

            /* ECRW(Arg0: 16-bit EC XRAM address, Arg1: u8 value) -> 0 on success */
            Method (ECRW, 2, Serialized)
            {
                INIT ()
                Local1 = (Arg1 & 0xFF)
                If ((Arg0 >= 0x0400) && (Arg0 <= 0x04FF))
                {
                    Local0 = (Arg0 - 0x0400)
                    EC04 [Local0] = Local1
                    OBSR (0x57, Arg0, Local1)
                    Return (0x00)
                }
                If ((Arg0 >= 0x0700) && (Arg0 <= 0x07FF))
                {
                    Local0 = (Arg0 - 0x0700)
                    EC07 [Local0] = Local1
                    OBSR (0x57, Arg0, Local1)
                    Return (0x00)
                }
                If ((Arg0 >= 0x1800) && (Arg0 <= 0x181F))
                {
                    Local0 = (Arg0 - 0x1800)
                    EC18 [Local0] = Local1
                    OBSR (0x57, Arg0, Local1)
                    Return (0x00)
                }
                Return (0xFF)
            }

            /* Helper reading 1 byte from SMTB or 0x00 if index >= 0x10 */
            Method (SMRB, 1, Serialized)
            {
                If (Arg0 < 0x10)
                {
                    Return (DerefOf (SMTB [Arg0]))
                }
                Return (0x00)
            }

            /*
             * SMRW(Arg0: Buffer 16..=64 bytes) -> u32 little-endian dword at Arg0[1]
             * Preserves CreateField(..., WRBF) bit 8..127 requirement matching acpi_shim.c.
             */
            Method (SMRW, 1, Serialized)
            {
                Local0 = SizeOf (Arg0)
                If ((Local0 < 0x10) || (Local0 > 0x40))
                {
                    Return (0x00000000)
                }
                CreateField (Arg0, 0x08, 0x78, WRBF)
                Local1 = DerefOf (Arg0 [0x00])
                Local2 = DerefOf (Arg0 [0x01])
                If (Local1 != 0xBB)
                {
                    Return (0x00000000)
                }
                Local3 = SMRB (Local2)
                Local4 = (SMRB (Local2 + 0x01) << 8)
                Local5 = (SMRB (Local2 + 0x02) << 16)
                Local6 = (SMRB (Local2 + 0x03) << 24)
                Local7 = (Local3 | Local4 | Local5 | Local6)
                If (ToInteger (WRBF) == 0xFFFFFFFF)
                {
                    Return (Local7)
                }
                Return (Local7)
            }

            /* PWUP(Arg0: level 0..=7) -> applied level; notifies \_SB.WMID 0xD0 */
            Method (PWUP, 1, Serialized)
            {
                INIT ()
                If (Arg0 > 0x07)
                {
                    Return (0xFF)
                }
                Local0 = (Arg0 & 0x07)
                EC04 [0x31] = Local0
                Local2 = DerefOf (EC07 [0xC7])
                EC07 [0xC7] = ((Local2 & 0xE3) | (Local0 << 2))
                Local1 = (0xC0 | Local0)
                EC04 [0x32] = Local1
                OBSR (0x50, 0x0000, Local0)
                OBSR (0x51, 0x0000, Local1)
                Notify (\_SB.WMID, 0xD0)
                Return (Local0)
            }

            /* PWBT(Arg0: 1/8 W base TGP limit) */
            Method (PWBT, 1, Serialized)
            {
                BTGP = Arg0
                OBSR (0x42, 0x0000, Arg0)
                Return (0x00)
            }

            /* PWDB(Arg0: 1/8 W dynamic boost limit) */
            Method (PWDB, 1, Serialized)
            {
                DBST = Arg0
                OBSR (0x44, 0x0000, Arg0)
                Return (0x00)
            }
        }

        /* Clean-room Display MUX device discovered via MXDS + MXDM */
        Device (MUX0)
        {
            Name (_ADR, 0x00)
            Name (ACTV, 0x01) /* UWCC_MUX_ACTIVE_IGPU */
            Name (BMOD, 0x03) /* UWCC_MUX_MODE_MSHYBRID */

            Method (_STA, 0, NotSerialized)
            {
                Return (0x0F)
            }

            Method (MXDS, 1, NotSerialized)
            {
                Local0 = Arg0
                If (Local0 == 0xFFFFFFFF)
                {
                    Return (ACTV)
                }
                Return (ACTV)
            }

            Method (MXDM, 1, Serialized)
            {
                If (Arg0 == 0x00)
                {
                    Return (BMOD)
                }
                If ((Arg0 >= 0x01) && (Arg0 <= 0x04))
                {
                    BMOD = Arg0
                    \_SB.INOU.OBSR (0x4D, 0x0000, Arg0)
                    Return (0x01)
                }
                Return (0x00)
            }
        }

        /* Clean-room WMI device exposing GUIDs ABBC0F6F (method) and ABBC0F72 (event) */
        Device (WMID)
        {
            Name (_HID, "PNP0C14")
            Name (_UID, "UCCWMI")

            Method (_STA, 0, NotSerialized)
            {
                Return (0x0F)
            }

            Name (_WDG, Buffer (0x28)
            {
                0x6F, 0x0F, 0xBC, 0xAB, 0xA1, 0x8E, 0xD1, 0x11,
                0x00, 0xA0, 0xC9, 0x06, 0x29, 0x10, 0x00, 0x00,
                0x41, 0x41, 0x01, 0x02,
                0x72, 0x0F, 0xBC, 0xAB, 0xA1, 0x8E, 0xD1, 0x11,
                0x00, 0xA0, 0xC9, 0x06, 0x29, 0x10, 0x00, 0x00,
                0xD0, 0x00, 0x01, 0x08
            })

            Method (WMAA, 3, NotSerialized)
            {
                If (Arg0 != 0x00)
                {
                    Return (0xFFFFFFFF)
                }
                Local0 = Arg1
                If (Local0 == 0x00)
                {
                    Return (0xFFFFFFFF)
                }
                Return (Arg2)
            }

            Method (_WED, 1, NotSerialized)
            {
                If (Arg0 == 0xD0)
                {
                    Return (DerefOf (\_SB.INOU.EC04 [0x32]))
                }
                Return (0x00)
            }
        }
    }
}
