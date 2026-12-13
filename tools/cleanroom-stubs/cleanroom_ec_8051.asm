; SPDX-License-Identifier: GPL-3.0-or-later
; Clean-room 8051 EC stub
; 0x0410 temp, 0x0420 fan_req
; 0x0421 fan_out, 0x0430 pwup
; 0x0431 pw_out, 0x0440 cnt
ORG 0x0000
    LJMP MAIN

MAIN:
    ; init fan_out
    MOV DPTR, #0x0421
    MOV A, #0x40
    MOVX @DPTR, A
    ; zero pw_out & cnt
    CLR A
    MOV DPTR, #0x0431
    MOVX @DPTR, A
    MOV DPTR, #0x0440
    MOVX @DPTR, A
    NOP

LOOP:
    ; read temp
    MOV DPTR, #0x0410
    MOVX A, @DPTR
    ; temp >= 85C?
    CJNE A, #0x55, CHK_HOT

CHK_HOT:
    JNC FORCE_MAX

    ; read fan_req
    MOV DPTR, #0x0420
    MOVX A, @DPTR
    ; fan_req < 200?
    CJNE A, #0xC8, CHK_MAX

CHK_MAX:
    JC APPLY_FAN

FORCE_MAX:
    ; cap at 0xC8
    MOV A, #0xC8

APPLY_FAN:
    ; write fan_out
    MOV DPTR, #0x0421
    MOVX @DPTR, A

    ; mask pwup -> pw_out
    MOV DPTR, #0x0430
    MOVX A, @DPTR
    ANL A, #0x07
    INC DPTR
    MOVX @DPTR, A

    ; inc heartbeat
    MOV DPTR, #0x0440
    MOVX A, @DPTR
    INC A
    MOVX @DPTR, A

    ; next iter
    SJMP LOOP
