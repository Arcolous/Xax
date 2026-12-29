/* SPDX-License-Identifier: GPL-3.0-only */
/* SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me> */

/* Original and slim MT76x2 adapters. Boot with MAC transmit and receive disabled. */
    .section .vectors, "ax"
    .global _start
_start:
    j reset
    .rept 15
    j stopped
    .endr

reset:
    /* Finish the handoff before masking interrupts. */
    movi $r0, 0x8000
    jal xax_delay
    setgie.d
    setend.l
    dsb
    isb
    movi $r0, 0
    jal xax_light
    la $sp, __stack_top
    la $r0, __sample
    jal xax_wake_selftest
    bnez $r0, stopped
    /* The host supplies mode flags immediately after the synthetic input. */
    la $r0, __sample
    lwi $r1, [$r0 + 228]
    jal xax_usb_run
stopped:
#ifdef XAX_WAKE_RX
    /* Any exception in the listener must silence the MAC. */
    li $r0, 0x411004
    movi $r1, 0
    swi $r1, [$r0]
    dsb
halt:
    j halt
#else
    j stopped
#endif

    .global xax_delay
xax_delay:
    addi $r0, $r0, -1
    bnez $r0, xax_delay
    ret

    .global xax_light
xax_light:
    li $r1, 0x400270
    swi $r0, [$r1 + 0x1c]
    dsb
    li $r2, 0x800000
    swi $r2, [$r1]
    dsb
    ret

    /* Endpoint zero requires a halfword store for the 2-byte GET_STATUS. */
    .global xax_read32
xax_read32:
    lwi $r0, [$r0]
    dsb
    ret
    .global xax_write32
xax_write32:
    swi $r1, [$r0]
    dsb
    ret
    .global xax_write16
xax_write16:
    shi $r1, [$r0]
    dsb
    ret
    .section .note.GNU-stack, "", @progbits

#ifdef XAX_WAKE_RX
    .text
    .global xax_write8
xax_write8:
    sbi $r1, [$r0]
    dsb
    ret
#endif
