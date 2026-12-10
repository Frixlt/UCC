; SPDX-License-Identifier: GPL-3.0-or-later
; Clean-room 8051 EC stub
; 0x0410 temp, 0x0420 fan_req
; 0x0421 fan_out, 0x0430 pwup
; 0x0431 pw_out, 0x0440 cnt
ORG 0x0000
    LJMP MAIN

MAIN:
    CLR A
    MOV DPTR, #0x0421
    MOV A, #0x40
    MOVX @DPTR, A
    CLR A
    MOV DPTR, #0x0431
    MOVX @DPTR, A
    MOV DPTR, #0x0440
    MOVX @DPTR, A
    NOP

LOOP:
    MOV DPTR, #0x0410
    MOVX A, @DPTR
    MOV R0, A

    MOV DPTR, #0x0420
    MOVX A, @DPTR
    CJNE A, #0xC8, CHK_MAX
    SJMP SAVE_FAN

CHK_MAX:
    JC SAVE_FAN
    MOV A, #0xC8

SAVE_FAN:
    MOV R1, A

    MOV A, R0
    CJNE A, #0x55, CHK_HOT
    SJMP FORCE_MAX

CHK_HOT:
    JC USE_REQ

FORCE_MAX:
    MOV A, #0xC8
    SJMP APPLY_FAN

USE_REQ:
    MOV A, R1

APPLY_FAN:
    MOV DPTR, #0x0421
    MOVX @DPTR, A

    MOV DPTR, #0x0430
    MOVX A, @DPTR
    ANL A, #0x07
    MOV DPTR, #0x0431
    MOVX @DPTR, A

    MOV DPTR, #0x0440
    MOVX A, @DPTR
    INC A
    MOVX @DPTR, A

    SJMP LOOP
