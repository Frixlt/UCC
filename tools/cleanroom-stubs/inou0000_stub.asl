/*
 * Clean-room ACPI ASL stub for INOU0000 and WMI event GUID ABBC0F72 (Phase 0b).
 *
 * Public CI test fixture only: contains zero vendor firmware tables or OEM dumps.
 * Models ECRR, ECRW, SMRW (including WRBF 16-byte buffer requirement / AE_AML_BUFFER_LIMIT),
 * PWUP (levels 0..=7), _Qxx EC query dispatch, and WMI event notification ABBC0F72.
 */

Scope (\_SB)
{
    Device (INOU)
    {
        Name (_HID, "INOU0000")
        Name (_UID, 0x00)

        /* Clean-room EC XRAM backing window (0x0400..0x0FFF) */
        OperationRegion (XRAM, EmbeddedControl, 0x0400, 0x0C00)
        Field (XRAM, ByteAcc, Lock, Preserve)
        {
            Offset (0x0032),
            WMIE, 8,        /* 0x0432: latched WMI event code */
            Offset (0x03C7),
            PWSR, 8         /* 0x07C7: BIT(1) LC boost, BIT(4:2) PWUP level */
        }

        /* Clean-room 12-byte Smart APC parameter table */
        Name (SMTB, Buffer (0x0C)
        {
            0x2D, 0x41, 0x5A, 0x1E, 0x19, 0x14,
            0x01, 0x37, 0x00, 0xFF, 0xFF, 0xFF
        })

        Name (PWLV, 0x00)

        /*
         * ECRR(Arg0: 16-bit EC XRAM address in 0x0400..0x0FFF) -> u8
         */
        Method (ECRR, 1, Serialized)
        {
            If ((Arg0 < 0x0400) || (Arg0 > 0x0FFF))
            {
                Return (0xFF)
            }
            Local0 = (Arg0 - 0x0400)
            OperationRegion (ERGN, EmbeddedControl, Arg0, 0x01)
            Field (ERGN, ByteAcc, NoLock, Preserve)
            {
                EBYT, 8
            }
            Return (EBYT)
        }

        /*
         * ECRW(Arg0: 16-bit EC XRAM address, Arg1: u8 value) -> 0 on success
         */
        Method (ECRW, 2, Serialized)
        {
            If ((Arg0 < 0x0400) || (Arg0 > 0x0FFF))
            {
                Return (0xFF)
            }
            OperationRegion (EWGN, EmbeddedControl, Arg0, 0x01)
            Field (EWGN, ByteAcc, NoLock, Preserve)
            {
                WBYT, 8
            }
            WBYT = (Arg1 & 0xFF)
            Return (0x00)
        }

        /*
         * SMRW(Arg0: Buffer >= 16 bytes, <= 64 bytes) -> Buffer(16)
         *
         * Unconditionally defines WRBF at bits 8..103 (bytes 1..12) to mirror the
         * AE_AML_BUFFER_LIMIT hazard when a caller supplies a short (< 16-byte) buffer.
         */
        Method (SMRW, 1, Serialized)
        {
            CreateByteField (Arg0, 0x00, SMOP)
            CreateByteField (Arg0, 0x01, SMAD)
            CreateByteField (Arg0, 0x02, SMVL)
            CreateField (Arg0, 0x08, 0x60, WRBF)

            Name (RBUF, Buffer (0x10) { 0x00 })
            If (SMOP == 0xBB)
            {
                /* Read key from 12-byte clean-room table */
                If (SMAD < 0x0C)
                {
                    Local0 = DerefOf (SMTB [SMAD])
                    RBUF [0x00] = 0xBB
                    RBUF [0x01] = SMAD
                    RBUF [0x02] = Local0
                }
            }
            ElseIf (SMOP == 0xCC)
            {
                /* Write key into 12-byte clean-room table */
                If (SMAD < 0x0C)
                {
                    SMTB [SMAD] = SMVL
                    RBUF [0x00] = 0xCC
                    RBUF [0x01] = SMAD
                    RBUF [0x02] = SMVL
                }
            }
            Return (RBUF)
        }

        /*
         * PWUP(Arg0: level 0..=7) -> applied level
         * Updates 0x07C7 BIT(4:2) and triggers WMI EV_HWOC (0x00C2).
         */
        Method (PWUP, 1, Serialized)
        {
            Local0 = (Arg0 & 0x07)
            PWLV = Local0
            PWSR = ((PWSR & 0xE3) | (Local0 << 2))
            WMIE = 0xC2
            Notify (\_SB.WMID, 0xD0)
            Return (Local0)
        }

        /* EC Query handlers (_Qxx) -> WMI ABBC0F72 */
        Method (_Q10, 0, NotSerialized)
        {
            WMIE = 0xAB
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_Q40, 0, NotSerialized)
        {
            WMIE = 0xC2
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_Q66, 0, NotSerialized)
        {
            WMIE = 0xBB
            Notify (\_SB.WMID, 0xD0)
        }
    }

    /* Clean-room WMI event device exposing GUID ABBC0F72-8EA1-11D1-00A0-C90629100000 */
    Device (WMID)
    {
        Name (_HID, "PNP0C14")
        Name (_UID, "UCCWMI")

        /* _WDG descriptor: GUID ABBC0F72-8EA1-11D1-00A0-C90629100000, notify 0xD0 */
        Name (_WDG, Buffer (0x14)
        {
            0x72, 0x0F, 0xBC, 0xAB, 0xA1, 0x8E, 0xD1, 0x11,
            0x00, 0xA0, 0xC9, 0x06, 0x29, 0x10, 0x00, 0x00,
            0xD0, 0x00, 0x01, 0x08
        })

        Method (_WED, 1, NotSerialized)
        {
            If (Arg0 == 0xD0)
            {
                Return (\_SB.INOU.WMIE)
            }
            Return (0x00)
        }
    }
}
