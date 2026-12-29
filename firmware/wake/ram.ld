/* SPDX-License-Identifier: GPL-3.0-only */
/* SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me> */

/* The receive image reserves extra instruction space and dedicated
 * packet buffers. The upload never includes receive buffers or stack. */
ENTRY(_start)
MEMORY {
    ilm (rx) : ORIGIN = 0x080000, LENGTH = DEFINED(rx_build) ? 9216 : 4096
    dlm (rw) : ORIGIN = 0x110800, LENGTH = 2048
    packets (rw) : ORIGIN = 0x112000, LENGTH = 8192
}
SECTIONS {
    .text : {
        KEEP(*(.vectors))
        *(.text .text.*)
        . = ALIGN(4);
    } > ilm
    __sample = ORIGIN(dlm);
    .rodata (__sample + 256) : {
        *(.rodata .rodata.*)
        . = ALIGN(4);
    } > dlm
    .data : { *(.data* .sdata* .bss* .sbss* COMMON) } > dlm
    __stack_top = ORIGIN(dlm) + LENGTH(dlm);
    ASSERT(_start == ORIGIN(ilm), "reset vector must be first")
    ASSERT(SIZEOF(.data) == 0, "no runtime data initialization")
    xax_profile = __sample + 512;
    ASSERT(. <= xax_profile, "constants overlap profile")
    xax_descriptors = xax_profile + 100;
    ASSERT(xax_descriptors + 124 <= __stack_top - 1024, "insufficient stack space")
    ASSERT(__stack_top == 0x111000, "receive descriptors follow the stack")
    .packets (NOLOAD) : { *(.packets) } > packets
    ASSERT(SIZEOF(.packets) == (DEFINED(rx_build) ? 8192 : 0), "unexpected RX buffers")
}
