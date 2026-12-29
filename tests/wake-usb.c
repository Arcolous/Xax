// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// Verify each bus access of the RAM test without a receiver or cross compiler.
#include <assert.h>
#include "../firmware/wake/usb.h"

enum { ISR = 0x402080, CSR = 0x402100, COUNT = 0x402108, FIFO = 0x402300 };
enum { POWER = 0x404404, INTR = 0x40441c, FRAME = 0x40443c, DELAY = 1, HALF = 2 };
struct access {
    uint32_t address, value;
    bool write;
};
static const struct access *next;
static unsigned left;

uint32_t xax_read32(uint32_t addr)
{
    assert(left && !next->write && next->address == addr);
    --left;
    return (next++)->value;
}

void xax_write32(uint32_t addr, uint32_t value)
{
    assert(left && next->write && next->address == addr && next->value == value);
    --left;
    ++next;
}

void xax_light(uint32_t pattern) { (void)pattern; assert(false); }
void xax_delay(uint32_t ticks) { xax_write32(DELAY, ticks); }
void xax_write16(uint32_t addr, uint32_t value)
{
    assert(addr == FIFO);
    xax_write32(HALF, value);
}

#define READ(a, v) {a, v, false}
#define WRITE(a, v) {a, v, true}
#define CHECK(call, ...) do { \
    const struct access trace[] = {__VA_ARGS__}; \
    next = trace; \
    left = sizeof(trace) / sizeof(trace[0]); \
    call; \
    assert(!left); \
} while (0)
#define POLL(was_pending, gpio, expected, ...) do { \
    state.pending = was_pending; \
    CHECK(xax_usb_poll(&state, gpio), __VA_ARGS__); \
    assert(state.pending == expected); \
} while (0)
#define SETUP(req, idx) READ(ISR, 1), WRITE(ISR, 1), READ(CSR, 0x20040), \
    READ(COUNT, 8), READ(FIFO, req), READ(FIFO, idx)
#define EVENT(value) READ(INTR, value), WRITE(INTR, value), READ(ISR, 0)

static void suspend_test(struct sample *sample)
{
    struct xax_usb state = {0};
    // Report-only mode must reject SET_FEATURE. Bad calibration cannot arm.
    POLL(false, true, false, SETUP(0x10300, 0), WRITE(CSR, 0x2020040));
    assert(!state.remote);
    CHECK(xax_usb_init(&state, sample, 1),
          READ(FRAME, 3), WRITE(DELAY, 8192), READ(FRAME, 8),
          READ(FRAME, 8), WRITE(DELAY, 32768), READ(FRAME, 8));
    assert(!state.ticks);
    CHECK(xax_usb_init(&state, sample, 1),
          READ(FRAME, 2046), WRITE(DELAY, 8192), READ(FRAME, 3),
          READ(FRAME, 3), WRITE(DELAY, 32768), READ(FRAME, 23),
          WRITE(INTR, 39), READ(0x404418, 8), WRITE(0x404418, 47));
    assert(state.pulse_ms == 5);
    POLL(false, true, false, EVENT(1));
    POLL(false, false, false, READ(INTR, 0), READ(ISR, 0));
    POLL(false, true, false, EVENT(2));
    assert(state.suspends == 1 && state.resume_irqs == 1 && !state.pulses);
    POLL(false, true, true, READ(INTR, 0), SETUP(0x80, 0x20000),
         WRITE(CSR, 0x120040), WRITE(HALF, 0), WRITE(CSR, 0x140040));
    assert(state.host_checks == 1);
    POLL(false, true, false, READ(INTR, 0), SETUP(0x10300, 0), WRITE(CSR, 0xa0040));
    assert(state.remote);
    POLL(false, true, true, READ(INTR, 0), SETUP(0x80, 0x20000),
         WRITE(CSR, 0x120040), WRITE(HALF, 2), WRITE(CSR, 0x140040));
    POLL(true, true, false, READ(INTR, 0), READ(ISR, 1), WRITE(ISR, 1),
         READ(CSR, 0x100040), WRITE(CSR, 0x180040));
    assert(state.host_checks == 1);
    // A changed pairing flag in the beacon prevents arming.
    struct xax_usb armed = state;
    sample->radio.slot[20 + 46] ^= 1;
    POLL(false, true, false, EVENT(1));
    POLL(false, false, false, READ(INTR, 0), READ(ISR, 0));
    sample->radio.slot[20 + 46] ^= 1;
    state = armed;
    // A held button, advancing frames or a resume event cannot trigger wake.
    POLL(false, false, false, EVENT(1));
    POLL(false, false, false, READ(INTR, 0), READ(ISR, 0));
    POLL(false, true, false, READ(INTR, 0), READ(ISR, 0));
    // An unknown sender and a bad FCS must never reach the power register.
    for (unsigned i = 0; i < 2; ++i) {
        unsigned byte = i ? 32 + 10 : 1;
        sample->rx[byte] ^= 1;
        POLL(false, false, false, READ(INTR, 0), READ(ISR, 0));
        sample->rx[byte] ^= 1;
        POLL(false, true, false, READ(INTR, 0), READ(ISR, 0));
    }
    struct xax_usb ready = state;
    POLL(false, false, false, READ(INTR, 0), READ(POWER, 0x60),
         READ(FRAME, 50), WRITE(DELAY, 32768), READ(FRAME, 51), READ(ISR, 0));
    state = ready;
    POLL(false, false, false, READ(INTR, 0), READ(POWER, 0x60),
         READ(FRAME, 51), WRITE(DELAY, 32768), READ(FRAME, 51), READ(INTR, 2), READ(ISR, 0));
    POLL(false, false, false, EVENT(2));
    assert(!state.suspended && !state.pulses);
    state = ready;
    POLL(false, false, false, EVENT(4));
    assert(!state.remote && !state.ticks);
    state = ready;
    POLL(false, false, false, READ(INTR, 0), READ(POWER, 0x60),
         READ(FRAME, 51), WRITE(DELAY, 32768), READ(FRAME, 51),
         READ(INTR, 0), READ(ISR, 0), WRITE(POWER, 0x64),
         WRITE(DELAY, 8192), WRITE(POWER, 0x60), READ(ISR, 0));
    POLL(false, true, false, READ(INTR, 0), READ(ISR, 0));
    POLL(false, false, false, READ(INTR, 0), READ(ISR, 0));
    // The original receiver did not report a second RESUME interrupt
    // after its own pulse. Require Linux's device status request instead.
    POLL(false, true, true, READ(INTR, 0), SETUP(0x80, 0x20000),
         WRITE(CSR, 0x120040), WRITE(HALF, 2), WRITE(CSR, 0x140040));
    POLL(false, true, false, READ(INTR, 0), SETUP(0x10100, 0), WRITE(CSR, 0xa0040));
    assert(!state.remote && !state.suspended && state.pulses == 1);
    assert(state.resume_irqs == 1 && state.host_checks == 2);
}

static void handoff_test(struct sample *sample)
{
    struct xax_usb state;
    xax_usb_init(&state, sample, 4);
    assert(state.handoff && !state.remote && !state.ticks);
    POLL(false, true, false, SETUP(0x10300, 0), WRITE(CSR, 0x2020040));
    // No request can arm wake or read arbitrary addresses in this mode.
    assert(!state.remote);
#define REPORT(code) READ(0x41111c, 9000), WRITE(CSR, 0x120040), \
    WRITE(FIFO, 0x02584158), WRITE(FIFO, 0x34120000 | (code)), \
    READ(FRAME, 135), WRITE(FIFO, 135), WRITE(FIFO, 9000), WRITE(CSR, 0x140040)
    POLL(false, true, true, SETUP(0x341258c0, 0x104158), READ(0x411004, 12), REPORT(1));
    POLL(true, true, true, SETUP(0x341258c0, 0x104158),
         READ(0x411004, 0), READ(0x411200, 1), REPORT(1));
    POLL(true, true, true, SETUP(0x341258c0, 0x104158),
         READ(0x411004, 0), READ(0x411200, 0),
         READ(0x41108c, 0xff7f), READ(0x411114, 0x640), REPORT(2));
    uint32_t words[21] = {0};
    for (unsigned i = 0; i < sizeof(sample->radio.slot); ++i)
        words[i / 4] |= (uint32_t)sample->radio.slot[i] << (8 * (i % 4));
#define SLOT(i) READ(0x41c000 + 4 * (i), words[i])
    for (unsigned i = 0; i < 2; ++i) {
        POLL(true, true, true, SETUP(0x341258c0, 0x104158),
             READ(0x411004, 0), READ(0x411200, 0),
             READ(0x41108c, 0xff7f), READ(0x411114, 0x1f0640),
             SLOT(0), SLOT(1), SLOT(2), SLOT(3), SLOT(4), SLOT(5), SLOT(6),
             SLOT(7), SLOT(8), SLOT(9), SLOT(10), SLOT(11), SLOT(12), SLOT(13),
             SLOT(14), SLOT(15), SLOT(16), SLOT(17), SLOT(18), SLOT(19), SLOT(20),
             REPORT(i ? 3 : 0));
        words[20] ^= 0x80000000u;
    }
#undef SLOT
#undef REPORT
}

void xax_test_usb(struct sample *sample)
{
    struct xax_usb state = {0};
    // Acknowledge only EP0. A second SETUP can supersede an unfinished IN.
    for (unsigned held = 0; held <= 1; ++held) {
        POLL(held, !held, true,
             READ(ISR, 0x10003), WRITE(ISR, 0x10001),
             READ(CSR, 0x20040), READ(COUNT, 8),
             READ(FIFO, 0x341258c0), READ(FIFO, 0x00104158),
             WRITE(CSR, 0x120040), WRITE(FIFO, 0x01584158),
             WRITE(FIFO, 0x34120000 | held),
             READ(0x40443c, 135), WRITE(FIFO, 135),
             WRITE(FIFO, 0), WRITE(CSR, 0x140040));
    }
    POLL(true, 0, true, READ(ISR, 2));
    POLL(true, 0, true, READ(ISR, 1), WRITE(ISR, 1), READ(CSR, 0x140040));
    POLL(true, 0, false, READ(ISR, 1), WRITE(ISR, 1),
         READ(CSR, 0x100040), WRITE(CSR, 0x180040));
    POLL(true, 0, false, READ(ISR, 0x10000), WRITE(ISR, 0x10000), READ(CSR, 64));
    // Bad setup length, direction, request, index or response length.
    POLL(false, 0, false, READ(ISR, 1), WRITE(ISR, 1),
         READ(CSR, 0x20040), READ(COUNT, 9), WRITE(CSR, 0x2020040));
    for (unsigned i = 0; i < 4; ++i) {
        POLL(false, 0, false, READ(ISR, 1), WRITE(ISR, 1),
             READ(CSR, 0x20040), READ(COUNT, 8),
             READ(FIFO, 0x58c0 ^ (i == 0 ? 0x80 : i == 1 ? 0x100 : 0)),
             READ(FIFO, 0x104158 ^ (i == 2 ? 1 : i == 3 ? 0x10000 : 0)),
             WRITE(CSR, 0x2020040));
    }
    POLL(false, 0, false, READ(ISR, 1), WRITE(ISR, 1),
         READ(CSR, 0x2400040), WRITE(CSR, 0x400040));
    suspend_test(sample);
    handoff_test(sample);
}
