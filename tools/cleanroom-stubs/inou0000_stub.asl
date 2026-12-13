// SPDX-License-Identifier: GPL-3.0-or-later
/*
 * Clean-room ACPI ASL stub for INOU0000 and WMI GUIDs ABBC0F6F / ABBC0F72 (Phase 2).
 *
 * Public CI test fixture only: contains zero vendor firmware tables or OEM dumps.
 * Models ECRR, ECRW, SMRW (including WRBF 16-byte buffer requirement / AE_AML_BUFFER_LIMIT),
 * PWUP (levels 0..=7), _Qxx EC query dispatch (_Q10, _Q11, _Q40, _Q66, _QA7, _QAB, _QAC,
 * _QB0, _QC8), and WMI command/event interfaces ABBC0F6F and ABBC0F72.
 *
 * All backing storage uses ASL RAM buffers (XRAM 0x0400..=0x0FFF, FRAM 0x1800..=0x181F)
 * synchronized with Mutex (ECMX, 0x00) instead of a real EC OpRegion / EC device so C07
 * leak-guard hygiene holds and ACPICA evaluates ECRR/ECRW without an EC OpRegion handler.
 */

Scope (\_SB)
{
    Device (INOU)
    {
        Name (_HID, "INOU0000")
        Name (_UID, 0x00)

        Mutex (ECMX, 0x00)

        /* Clean-room EC XRAM backing window (0x0400..=0x0FFF, 3072 bytes) */
        Name (XRAM, Buffer (0x0C00) {})
        /* Clean-room legacy PWM window (0x1800..=0x181F, covers 0x1804 / 0x1809) */
        Name (FRAM, Buffer (0x20) {})

        /* Synchronized named mirrors for XRAM 0x0431, 0x0432, and 0x07C7 */
        Name (PWAP, 0x00)
        Name (WMIE, 0x00)
        Name (PWSR, 0x00)

        /* Clean-room 12-byte Smart APC parameter table */
        Name (SMTB, Buffer (0x0C)
        {
            0x2D, 0x41, 0x5A, 0x1E, 0x19, 0x14,
            0x01, 0x37, 0x00, 0xFF, 0xFF, 0xFF
        })

        /* ECRR(Arg0: 16-bit EC XRAM address in 0x0400..=0x0FFF or 0x1800..=0x181F) -> u8 */
        Method (ECRR, 1, Serialized)
        {
            Local0 = 0xFF
            Acquire (ECMX, 0xFFFF)
            If ((Arg0 >= 0x0400) && (Arg0 <= 0x0FFF))
            {
                Local1 = (Arg0 - 0x0400)
                Local0 = DerefOf (XRAM [Local1])
            }
            ElseIf ((Arg0 >= 0x1800) && (Arg0 <= 0x181F))
            {
                Local1 = (Arg0 - 0x1800)
                Local0 = DerefOf (FRAM [Local1])
            }
            Release (ECMX)
            Return (Local0)
        }

        /* ECRW(Arg0: 16-bit EC XRAM address, Arg1: u8 value) -> 0 on success */
        Method (ECRW, 2, Serialized)
        {
            Local0 = 0xFF
            Local2 = (Arg1 & 0xFF)
            Acquire (ECMX, 0xFFFF)
            If ((Arg0 >= 0x0400) && (Arg0 <= 0x0FFF))
            {
                Local1 = (Arg0 - 0x0400)
                XRAM [Local1] = Local2
                If (Arg0 == 0x0431)
                {
                    PWAP = Local2
                }
                ElseIf (Arg0 == 0x0432)
                {
                    WMIE = Local2
                }
                ElseIf (Arg0 == 0x07C7)
                {
                    PWSR = Local2
                }
                Local0 = 0x00
            }
            ElseIf ((Arg0 >= 0x1800) && (Arg0 <= 0x181F))
            {
                Local1 = (Arg0 - 0x1800)
                FRAM [Local1] = Local2
                Local0 = 0x00
            }
            Release (ECMX)
            Return (Local0)
        }

        /*
         * SMRW(Arg0: Buffer >= 16 bytes, <= 64 bytes) -> Buffer(16) or Buffer(0) on invalid op/addr.
         * Unconditionally defines WRBF at bits 8..127 to mirror AE_AML_BUFFER_LIMIT on short
         * inputs, and triggers symmetric AE_AML_BUFFER_LIMIT when SizeOf (Arg0) > 0x40.
         */
        Method (SMRW, 1, Serialized)
        {
            If (SizeOf (Arg0) > 0x40)
            {
                Local2 = Buffer (0x40) {}
                CreateByteField (Local2, SizeOf (Arg0), OOBB)
                Local0 = OOBB
                Return (Buffer (0x00) {})
            }
            CreateByteField (Arg0, 0x00, SMOP)
            CreateByteField (Arg0, 0x01, SMAD)
            CreateByteField (Arg0, 0x02, SMVL)
            CreateField (Arg0, 0x08, 0x78, WRBF)
            Local3 = SizeOf (WRBF)

            If ((SMAD >= 0x0C) || (Local3 == 0x00))
            {
                Return (Buffer (0x00) {})
            }

            Local1 = Buffer (0x10) { 0x00 }
            If (SMOP == 0xBB)
            {
                Acquire (ECMX, 0xFFFF)
                Local0 = DerefOf (SMTB [SMAD])
                Release (ECMX)
                Local1 [0x00] = 0xBB
                Local1 [0x01] = SMAD
                Local1 [0x02] = Local0
                Return (Local1)
            }
            ElseIf (SMOP == 0xCC)
            {
                Acquire (ECMX, 0xFFFF)
                SMTB [SMAD] = SMVL
                Release (ECMX)
                Local1 [0x00] = 0xCC
                Local1 [0x01] = SMAD
                Local1 [0x02] = SMVL
                Return (Local1)
            }
            Return (Buffer (0x00) {})
        }

        /* PWUP(Arg0: level 0..=7) -> applied level; updates 0x07C7 BIT(4:2) & 0x0431 */
        Method (PWUP, 1, Serialized)
        {
            If (Arg0 > 0x07)
            {
                Return (0xFF)
            }
            Local0 = (Arg0 & 0x07)
            Acquire (ECMX, 0xFFFF)
            PWSR = ((PWSR & 0xE3) | (Local0 << 2))
            PWAP = Local0
            WMIE = 0xC2
            XRAM [0x03C7] = PWSR
            XRAM [0x0031] = PWAP
            XRAM [0x0032] = WMIE
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
            Return (Local0)
        }

        /*
         * Clean-room EC Query handlers (_Qxx) -> WMI ABBC0F72.
         * Placed on Device (INOU) as directly invocable test stubs because C07 leak-guard
         * excludes vendor EC device trees from this clean-room fixture.
         */
        Method (_Q10, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xAB
            XRAM [0x0032] = 0xAB
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_Q11, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xAE
            XRAM [0x0032] = 0xAE
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_Q40, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xC2
            XRAM [0x0032] = 0xC2
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_Q66, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xBB
            XRAM [0x0032] = 0xBB
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_QA7, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xA7
            XRAM [0x0032] = 0xA7
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_QAB, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xAB
            XRAM [0x0032] = 0xAB
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_QAC, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xAC
            XRAM [0x0032] = 0xAC
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_QB0, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xB0
            XRAM [0x0032] = 0xB0
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }

        Method (_QC8, 0, NotSerialized)
        {
            Acquire (ECMX, 0xFFFF)
            WMIE = 0xC8
            XRAM [0x0032] = 0xC8
            Release (ECMX)
            Notify (\_SB.WMID, 0xD0)
        }
    }

    /* Clean-room WMI device exposing GUIDs ABBC0F6F (method) and ABBC0F72 (event) */
    Device (WMID)
    {
        Name (_HID, "PNP0C14")
        Name (_UID, "UCCWMI")

        /* _WDG descriptors: ABBC0F6F (method AA) and ABBC0F72 (event notify 0xD0) */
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
                Acquire (\_SB.INOU.ECMX, 0xFFFF)
                Local0 = \_SB.INOU.WMIE
                Release (\_SB.INOU.ECMX)
                Return (Local0)
            }
            Return (0x00)
        }
    }
}
