// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// Exercise the USB command, DMA ownership and shutdown together. Every
// hardware write must appear on the allowlist, including on a failed start.
#include <assert.h>
#include <stdio.h>
#include <string.h>
#include "../firmware/wake/usb.h"

enum {
    ISR = 0x402080, CSR = 0x402100, COUNT = 0x402108, FIFO = 0x402300,
    INTR = 0x40441c, FRAME = 0x40443c, MAC = 0x411004, TSF = 0x41111c,
    PSE = 0x410800, PARAM = 0x410804, ROUTE = 0x41080c, FLOW = 0x410824, PDMA = 0x4109c4,
    CSO = 0x410808, FCE_810 = 0x410810, RX_STAT_0 = 0x411700, RX_STAT_2 = 0x411708,
    POWER = 0x404404, ENABLE = 0x404418,
    STRAP = 0x400200, CONFIG = 0x400204, RESET_CTRL = 0x40020c,
    RX = 0x4109b0, RING = 0x111000, BEACONS = 0x41170c,
};
const struct xax_rx_profile xax_profile = {2, {{2,3,4,5,6,7}, {2,9,8,7,6,2}}};
static struct sample sample;
static struct xax_usb usb;
static uint32_t regs[0x41c054 / 4], setup[2], reply[4];
static unsigned in, out, starts, pulses, resets;
const uint8_t xax_descriptors[124] = {
    18,1,1,2,0,0,0,64,0x5e,4,0xe6,2, [18]=9,2,74,0,1,1,2,160,250,
    [81]=0x67,0x89, [91]=0x45, [92]=5,15,12,0,1,7,16,2,30,244,
    [104]=4,3,9,4,14,3,49,0,50,0,51,0,52,0,53,0,54
};
static unsigned sent;
static uint8_t fifo[74];

static void emit(uint32_t word, unsigned length)
{
    assert(sent + length <= sizeof(fifo));
    for (unsigned i = 0; i < length; ++i)
        fifo[sent++] = word >> (8 * i);
}

void xax_write8(uint32_t a, uint8_t v)
{
    assert(usb.rebind.active && a == FIFO);
    emit(v, 1);
}
static bool busy;
static unsigned during_idle;
#define REG(a) regs[(a) / 4]

uint32_t xax_read32(uint32_t a)
{
    assert(a % 4 == 0 && a < sizeof(regs));
    if (a == FIFO) {
        assert(in < 2);
        return setup[in++];
    }
    uint32_t value = REG(a);
    if (a == BEACONS || a == RX_STAT_0 || a == RX_STAT_2)
        REG(a) = 0;
    if (a == PDMA && busy)
        value |= 8;
    return value;
}

void xax_write32(uint32_t a, uint32_t v)
{
    assert(a % 4 == 0 && a < sizeof(regs));
    if (usb.rebind.active && a == FIFO) {
        emit(v, 4);
        return;
    }
    if (a == FIFO) {
        assert(out < 4);
        reply[out++] = v;
        return;
    }
    if (a == INTR || a == ISR) {
        REG(a) &= ~v;
        return;
    }
    if (a == RESET_CTRL) {
        const unsigned expected[] = {0x110, 0x100, 0x300};
        assert(!REG(MAC) && !REG(PDMA) && !REG(PSE) && !usb.remote);
        assert(usb.rebind.active);
        assert(resets < 3 && expected[resets++] == v);
    } else if (usb.rebind.active && a == 0x402800) {
        assert(usb.rebind.reset && v == 0x08000003);
    } else if (usb.rebind.active && (a == PSE || a == PDMA)) {
        assert(!REG(MAC) && !usb.remote && !v);
    } else if (usb.rx.return_only && (a == PSE || a == PDMA)) {
        assert(!starts && !REG(MAC) && (!v || (a == PDMA && v == 0x40000040)));
    } else if (a == MAC && v) {
        assert(v == 12 && !starts++ && REG(PDMA) == 0x40000044);
        assert(REG(PSE) == 5 && REG(ROUTE) == 0x01ff0223);
        assert(REG(PARAM) == 0x00154f0f && REG(FLOW) == 0x60401c18);
        assert(REG(CSO) == 0x200 && REG(FCE_810) == 0);
        assert(REG(RX) == RING && REG(RX + 4) == 2);
        for (unsigned i = 0; i < 2; ++i) {
            assert(REG(RING + 16*i) == 0x112000 + i * 4096);
            assert(REG(RING + 16*i + 4) == 0x10000000);
        }
    } else if (a == PDMA) {
        assert(REG(MAC) == 0 && (v == 0x40000040 || v == 0x40000044));
    } else if (a == PARAM || a == FLOW) {
        assert(REG(MAC) == 0 && REG(PDMA) == 0x40000040);
        assert(v == (a == PARAM ? 0x00154f0f : 0x60401c18));
    } else if (a == FCE_810) {
        assert(REG(MAC) == 0 && REG(PDMA) == 0x40000040);
        assert(REG(a) == 0x1fff && !v);
    } else if (a == ENABLE) {
        assert(usb.rx.wake && v == 39);
    } else if (a == POWER) {
        assert(usb.rx.wake && usb.remote && usb.suspended && usb.rx.state == MATCHED);
        assert(!REG(MAC) && REG(PDMA) == 0x40000040 && !usb.listener.count);
        if (v == 0x65)
            assert(REG(a) == 0x61 && !pulses++);
        else
            assert(REG(a) == 0x65 && v == 0x61 && pulses == 1);
    } else {
        assert(a == CSR || a == MAC || a == ROUTE || a == 0x4109a8 ||
               a == RX || a == RX+4 || a == RX+8 || (a >= RING && a < RING+32));
    }
    REG(a) = v;
}

void xax_light(uint32_t v) { (void)v; assert(false); }
void xax_delay(uint32_t v)
{
    if (usb.rebind.active) {
        assert((resets == 1 && v == 64) || (resets == 2 && v == 2048));
        return;
    }
    assert(usb.rx.wake && (v == 8192 || v == 32768));
    if (!usb.suspended)
        REG(FRAME) += v == 8192 ? 5 : 20;
    else if (v == 32768) {
        if (during_idle == 1)
            ++REG(FRAME);
        if (during_idle == 2)
            REG(INTR) = 2;
    } else {
        assert(REG(POWER) == 0x65);
    }
}
void xax_write16(uint32_t a, uint32_t v)
{
    if (usb.rebind.active && a == FIFO) {
        emit(v, 2);
        return;
    }
    assert(usb.rx.wake && a == FIFO && !out && (v == 0 || v == 2));
    reply[out++] = v;
}

static void request(uint32_t command, uint32_t index)
{
    setup[0] = command;
    setup[1] = index;
    REG(ISR) = 1;
    REG(CSR) = 0x20040;
    REG(COUNT) = 8;
    in = out = 0;
    xax_usb_poll(&usb, true);
    assert(in == 2 && (usb.rx.wake || (!usb.ticks && !usb.remote)));
}

static void command(uint16_t tag, enum xax_rx_state state, enum xax_rx_error error)
{
    request(((uint32_t)tag << 16) | 0x59c0, 0x104158);
    assert(out == 4 && reply[0] == 0x03584158);
    assert(reply[1] == (((uint32_t)tag << 16) | (error << 8) | state));
    if (state != ACTIVE)
        assert(!REG(MAC) && !usb.listener.count);
    if (state != ACTIVE && starts)
        assert(REG(ROUTE) == 0x03ff0223 && REG(PDMA) == 0x40000040);
}

static void init(unsigned producer, unsigned proofs, unsigned mode)
{
    memset(regs, 0, sizeof(regs));
    busy = false;
    starts = pulses = during_idle = resets = sent = 0;
    REG(0x402800) = 0x08000003;
    REG(STRAP) = 1;
    REG(CONFIG) = 0x6801;
    REG(RESET_CTRL) = 0x100;
    REG(PDMA) = 0x44;
    REG(0x41108c) = sample.radio.bypass;
    REG(0x411114) = sample.radio.beacon_time;
    memcpy(&REG(0x41c000), sample.radio.slot, 84);
    REG(PSE) = 5;
    REG(PARAM) = 0xf6154f0f;
    REG(CSO) = 0x200;
    REG(FCE_810) = 0x1fff;
    REG(POWER) = mode == 32 ? 0x64f1 : 0x61;
    REG(ROUTE) = 0x03ff0233;
    REG(FLOW) = 0x60402c28;
    REG(RX + 12) = producer;
    REG(TSF) = UINT32_MAX - 1000;
    xax_usb_init(&usb, &sample, mode);
    for (unsigned i = 0; i < proofs; ++i) {
        uint32_t tag = i ? 0x62b50000 : 0x190a0000;
        request(tag | 0x58c0, 0x104158);
        assert(out == 4 && reply[0] == 0x02584158 && reply[1] == tag);
    }
}

static void reset(unsigned producer, unsigned proofs) { init(producer, proofs, 8); }

static void packet(unsigned index, unsigned flags, const uint8_t *peer)
{
    assert(index == usb.rx.consumer);
    uint8_t *p = xax_packets[index];
    memset(p, 0, 70);
    p[1] = flags;
    p[6] = 38;
    memcpy(p + 36, sample.policy + 10, 6);
    memcpy(p + 42, peer, 6);
    memcpy(p + 48, sample.policy + 16, 6);
    REG(RING + 16 * index + 4) = 0xc0460000;
    REG(RX + 12) = index ^ 1;
    REG(TSF) += 100000;
    REG(BEACONS) = 1 << 16;
}

static void frame_test(unsigned first)
{
    reset(first, 2);
    command(1, ACTIVE, OK);
    assert(!usb.rx.packets);
    packet(first, 0, (uint8_t[]){2,9,8,7,6,1}); // self-test sender is not saved
    command(2, ACTIVE, OK);
    assert(REG(RX + 8) == first && REG(RING + 16 * first + 4) == 0x50000000);
    packet(first ^ 1, 1, xax_profile.peers[0]); // CRC error
    command(3, ACTIVE, OK);
    packet(first, 0, xax_profile.peers[0]);
    REG(RING + 16 * first + 12) = 1u << 30; // MCU event, not a packet
    command(4, ACTIVE, OK);
    packet(first ^ 1, 0, xax_profile.peers[first]);
    command(5, MATCHED, OK);
    assert(reply[2] == 0x30004 && reply[3] == 0x460004);
    command(0xffff, MATCHED, OK);
    command(1, MATCHED, OK); // no second window
}

static void timeout_summary(void)
{
    reset(0, 2);
    REG(RX_STAT_0) = REG(RX_STAT_2) = 42;
    command(1, ACTIVE, OK);
    assert(!REG(RX_STAT_0) && !REG(RX_STAT_2));
    // One example of each class. A saved sender alone cannot match.
    const uint8_t kinds[] = {0x84, 0x08, 0x40, 0, 0};
    for (unsigned i = 0; i < sizeof(kinds); ++i) {
        unsigned index = i & 1;
        packet(index, i == 3, xax_profile.peers[1]);
        uint8_t *frame = xax_packets[index] + 32;
        frame[0] = kinds[i];
        if (i == 4)
            frame[4] ^= 1;
        command(2 + i, ACTIVE, OK);
    }
    REG(TSF) += 14500000;
    REG(RX_STAT_0) = 0x00020001;
    REG(RX_STAT_2) = 0x00040003;
    command(0xffff, TIMEOUT, OK);
    request(0xfffe59c0, 0x104158);
    assert(out == 4 && reply[0] == 0x04584158 && reply[1] == 0xfffe0003);
    assert(reply[2] == 0x01010102 && reply[3] == 0x03040101);
    for (unsigned i = 0; i < 2; ++i) {
        request(0xfffd59c0, 0x104158);
        assert(out == 4 && reply[0] == 0x05584158 && reply[1] == 0xfffd0003);
        assert(reply[2] == 0x00020001 && reply[3] == 0x00040003);
    }
}

static void bus_event(unsigned events)
{
    REG(INTR) = events;
    xax_usb_poll(&usb, false); // A held button must have no effect.
}

static void arm(void)
{
    init(0, 2, 16);
    request(0x624958c0, 0x104158);
    assert(out == 4 && reply[0] == 0x01584158 && reply[3] == 0x05000000);
    request(0x10300, 0);
    request(0x80, 0x20000);
    assert(out == 1 && reply[0] == 2 && usb.remote && !usb.listener.count && !starts);
    command(1, WAITING, OK); // The awake start command cannot start this mode.
}

static void controller_wake(void)
{
    init(0, 1, 16);
    request(0x10300, 0);
    assert(!usb.remote);
    bus_event(1);
    assert(!starts);
    arm();
    REG(TSF) += 60000000;
    bus_event(1);
    assert(!starts && usb.rx.state == CANCELED);
    // System sleep can spend > 7 s in a notifier before the kernel
    // sends DEVICE_REMOTE_WAKEUP. The live window starts at SUSPEND.
    init(0, 2, 16);
    REG(TSF) += 12000000;
    bus_event(0);
    assert(!starts && !pulses && usb.rx.state == WAITING);
    request(0x10300, 0);
    bus_event(1);
    assert(starts == 1 && usb.rx.state == ACTIVE);
    REG(TSF) += 5000000;
    packet(0, 0, xax_profile.peers[0]);
    bus_event(0);
    assert(pulses == 1 && usb.rx.state == MATCHED && !REG(MAC));
    arm();
    REG(0x41c040) ^= 1;
    bus_event(1);
    assert(!starts && usb.rx.state == FAULT);
    arm();
    request(0x10100, 0);
    bus_event(1);
    assert(!starts && !usb.remote);
    for (unsigned i = 0; i < 12; ++i) {
        arm();
        bus_event(1);
        assert(starts == 1 && usb.suspended && usb.rx.state == ACTIVE);
        packet(0, 0, (uint8_t[]){2,9,8,7,6,1});
        bus_event(0);
        packet(1, 1, xax_profile.peers[0]); // damaged
        REG(TSF) += 2000000; // The host is silent on the suspended bus.
        bus_event(0);
        assert(!pulses && usb.rx.state == ACTIVE);
        packet(0, 0, xax_profile.peers[1]);
        switch (i) {
        case 0: // Exactly one signal and no RESUME interrupt.
            bus_event(0);
            bus_event(0);
            assert(usb.rx.state == MATCHED && pulses == 1 && REG(POWER) == 0x61);
            request(0x80, 0x20000);
            request(0x10100, 0);
            request(0x302758c0, 0x104158);
            assert(out == 4 && reply[0] == 0x01584158 && reply[1] == 0x30270100);
            assert(reply[3] == 0x05010001);
            command(2, MATCHED, OK);
            command(0xffff, MATCHED, OK);
            request(0x10300, 0);
            assert(!usb.remote);
            bus_event(1);
            assert(pulses == 1 && starts == 1 && !REG(MAC));
            continue;
        case 1: bus_event(2); break;
        case 2: bus_event(4); break;
        case 3: bus_event(32); break;
        case 4: request(0x10100, 0); break;
        case 5: request(0x80, 0x20000); break;
        case 6: case 7: during_idle = i - 5; bus_event(0); break;
        case 8: busy = true; bus_event(0); break;
        case 9: REG(TSF) = usb.rx.start + 15000000; bus_event(0); break;
        case 10: bus_event(1); break;
        case 11: REG(POWER) |= 4; bus_event(0); break;
        }
        assert(!pulses && !REG(MAC) && !usb.listener.count);
    }
}

static void descriptor(unsigned type, unsigned length, unsigned offset, unsigned actual)
{
    sent = 0;
    request((type << 16) | 0x0680, (length << 16) | (type == 0x303 ? 0x409 : 0));
    assert(sent == (actual > 64 ? 64 : actual));
    while (usb.pending) {
        REG(ISR) = 1;
        REG(CSR) = 0x100040;
        xax_usb_poll(&usb, true);
    }
    assert(sent == actual && !memcmp(fifo, xax_descriptors + offset, actual));
}

static void enumeration(void)
{
    descriptor(0x100, 64, 0, 18);
    descriptor(0x200, 9, 18, 9);
    descriptor(0xf00, 5, 92, 5);
    descriptor(0xf00, 12, 92, 12);
    descriptor(0x300, 255, 104, 4);
    descriptor(0x303, 255, 108, 14);
    descriptor(0x200, 74, 18, 74);
    request(0x80500, 0);
    request(0x10900, 0);
    assert(!resets && !usb.rebind.addressed);
    bus_event(4);
    request(0x800500, 0);
    assert(!usb.rebind.addressed);
    request(0x80500, 0);
    assert(usb.rebind.addressed);
    request(0x10900, 0);
    assert(!resets);
    sent = 0;
    request(0x02000680, 74 << 16);
    assert(sent == 64 && usb.pending);
    request(0x10900, 0); // interrupted descriptor
    assert(!resets);
    bus_event(4);
    assert(!usb.rebind.addressed);
    request(0x80500, 0);
    descriptor(0x100, 8, 0, 8);
    descriptor(0x100, 18, 0, 18);
    descriptor(0x200, 0xffff, 18, 74);
    descriptor(0x303, 255, 108, 14);
    request(0x20900, 0);
    assert(!resets);
    request(0x10900, 0);
    request(0x10900, 0);
    assert(resets == 3);
}

static void resume_rebind(void)
{
    init(0, 2, 16);
    bus_event(1); // no SET_FEATURE from the host
    assert(!starts && !pulses && usb.rx.state == CANCELED);
    bus_event(2);
    request(0x80, 0x20000);
    request(0x524f5ac0, 0x104158);
    request(0x52535a40, 0x4158);
    assert(usb.rebind.active);
    enumeration();
    for (unsigned mode = 0; mode < 4; ++mode) {
        arm();
        request(0x524f5ac0, 0x104158);
        assert(!out && !usb.rebind.active);
        bus_event(1);
        if (mode == 0 || mode == 3) {
            packet(0, 0, xax_profile.peers[0]);
            bus_event(0);
            assert(pulses == 1);
        } else if (mode == 1) {
            bus_event(2);
        } else {
            REG(TSF) += 15000000;
            bus_event(0);
            bus_event(2);
        }
        request(0x80, 0x20000);
        request(0x524f5ac0, 0x104158);
        assert(!out && !usb.rebind.active);
        request(0x10100, 0);
        request(0x524f5ac0, 0x104158);
        assert(out == 4 && reply[0] == 0x06584158);
        if (mode == 3)
            REG(PDMA) |= 8;
        request(0x52535a40, 0x4158);
        assert(usb.rebind.active == (mode != 3));
        if (usb.rebind.active)
            enumeration();
        assert(pulses == (mode == 0 || mode == 3) && !REG(MAC));
    }
}

static void continuous_wake(void)
{
    enum { BUSY_AIR, QUIET_AIR, MANUAL, STOPPED_BEACON, DENIED };
    for (unsigned test = BUSY_AIR; test <= DENIED; ++test) {
        init(test == QUIET_AIR, 2, 64);
        assert(usb.rx.continuous && usb.rx.wake);
        if (test != DENIED)
            request(0x10300, 0);
        bus_event(1);
        if (test == DENIED) {
            assert(!starts && !pulses && usb.rx.state == CANCELED);
            continue;
        }
        assert(usb.rx.state == ACTIVE);
        // Cross repeated clock wraps with and without unrelated traffic.
        // A quiet port does not require host polls or controller keepalives.
        const unsigned three_days = 3 * 86400 * 1000000ULL / 102400;
        for (unsigned i = 0; i < three_days; ++i) {
            if (test == BUSY_AIR && i < 66000) {
                packet(i & 1, 0, (uint8_t[]){2,9,8,7,6,1});
                REG(TSF) += 2400;
            } else {
                REG(TSF) += 102400;
                REG(BEACONS) = 1 << 16;
            }
            bus_event(0);
            assert(usb.rx.state == ACTIVE && !pulses);
        }
        assert(usb.rx.beacons == UINT16_MAX);
        if (test != BUSY_AIR)
            assert(!usb.rx.packets && !usb.rx.frames);
        if (test == STOPPED_BEACON) {
            REG(TSF) += 500000;
            bus_event(0);
            assert(usb.rx.state == FAULT && usb.rx.error == NO_BEACONS && !REG(MAC) && !pulses);
            continue;
        }
        if (test == MANUAL) {
            bus_event(2);
            assert(usb.rx.state == CANCELED && !pulses && !REG(MAC));
        } else {
            unsigned slot = test == QUIET_AIR;
            packet(slot, 0, xax_profile.peers[slot]);
            bus_event(0);
            assert(pulses == 1 && !REG(MAC) && usb.rx.state == MATCHED);
            assert(usb.rx.packets == (test == BUSY_AIR ? UINT16_MAX : 1));
            assert(usb.rx.frames == usb.rx.packets);
        }
        request(0x80, 0x20000);
        request(0x10100, 0);
        command(2, test == MANUAL ? CANCELED : MATCHED, OK);
        command(0xffff, test == MANUAL ? CANCELED : MATCHED, OK);
        request(0x524f5ac0, 0x104158);
        request(0x52535a40, 0x4158);
        assert(usb.rebind.active);
        enumeration();
    }
}

static void return_to_loader(void)
{
    for (unsigned i = 0; i < 14; ++i) {
        init(0, i == 1 ? 1 : 2, i == 2 ? 8 : 32);
        request(0x52535a40, 0x4158); // inspection required first
        assert(!resets);
        request(0x524f5ac0, 0x104158);
        if (i != 1 && i != 2) {
            assert(out == 4 && reply[0] == 0x06584158 && reply[1] == 1);
            assert(reply[2] == 0x6801 && reply[3] == 0x100);
            request(0x159c0, 0x104158); // cannot start RX
            assert(!out && !starts);
        }
        switch (i) {
        case 3: REG(STRAP) ^= 1; break;
        case 4: REG(CONFIG) ^= 1; break;
        case 5: REG(RESET_CTRL) ^= 1; break;
        case 6: REG(0x41c040) ^= 1; break;
        case 7: REG(INTR) = 1; break;
        case 8: REG(PDMA) |= 8; break;
        case 9: REG(PSE) = 0; break;
        case 10: REG(POWER) |= 4; break;
        case 11: REG(POWER) &= ~1u; break;
        case 12: REG(POWER) &= ~32u; break;
        case 13: REG(POWER) &= ~64u; break;
        }
        request(0x52535a40, 0x4158);
        request(0x52535a40, 0x4158);
        assert(!starts && !pulses && !resets && usb.rebind.active == !i);
        if (!i)
            enumeration();
    }
}

int main(void)
{
    const uint8_t closed[56] = {
        [0]=128, [4]=255,255,255,255,255,255, 2,2,3,4,5,6, 2,2,3,4,5,6,
        [32]=100,0,0x31,0xc6, [38]=221,16,0,0x50,0xf2,0x11,1,16,0,0xa5,0x30,0x99,44
    };
    sample.radio = (struct xax_wake_radio){12,0xff7f,0x1f0640,{8,0,0,0x20,2,255,62,0}};
    memcpy(sample.policy, closed, sizeof(closed));
    memcpy(sample.radio.slot + 20, closed, sizeof(closed));
    memcpy(sample.radio.slot + 76, (uint8_t[]){5,4,0,1,0,0}, 6);
    timeout_summary();
    controller_wake();
    continuous_wake();
    return_to_loader();
    resume_rebind();
    for (unsigned i = 0; i < 2; ++i) {
        reset(0, i);
        command(1, FAULT, BAD_RADIO);
        assert(!starts);
        frame_test(i);
    }
    reset(0, 2);
    request(0x159c0, 0x104159);
    assert(!out && !starts);
    request(0x10300, 0);
    assert(!out && !starts);
    REG(0x41c040) ^= 1;
    command(1, FAULT, BAD_RADIO);
    reset(0, 2);
    REG(ROUTE) ^= 1;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    REG(ROUTE) = 0x03ff0223;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    REG(PSE) = 1;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    REG(PARAM) ^= 1;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    REG(CSO) = UINT32_MAX;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    REG(FCE_810) = 0;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    REG(FLOW) ^= 1;
    command(1, FAULT, BAD_ROUTE);
    reset(0, 2);
    busy = true;
    command(1, FAULT, DMA_BUSY);
    reset(2, 2);
    command(1, FAULT, BAD_QUEUE);
    for (unsigned i = 0; i < 8; ++i) {
        reset(0, 2);
        command(1, ACTIVE, OK);
        switch (i) {
        case 0:
            packet(0, 0, xax_profile.peers[0]);
            REG(RING) = 0;
            command(2, FAULT, BAD_POINTER);
            break;
        case 1:
            packet(0, 0, xax_profile.peers[0]);
            REG(RING + 4) = 0xd0010000;
            command(2, FAULT, BAD_LENGTH);
            break;
        case 2:
            REG(TSF) += 1000000;
            command(2, FAULT, HOST_LOST);
            break;
        case 3:
            REG(INTR) = 1;
            command(2, CANCELED, OK);
            break;
        case 4:
            command(0xffff, CANCELED, OK);
            break;
        case 5:
            for (unsigned j = 0; j < 4096; ++j)
                xax_usb_poll(&usb, true);
            command(2, FAULT, CLOCK_STUCK);
            break;
        case 6:
            REG(TSF) += 500000;
            command(2, FAULT, NO_BEACONS);
            break;
        case 7:
            for (unsigned j = 1; j < 30; ++j) {
                REG(BEACONS) = 5 << 16;
                REG(TSF) += 500000;
                command(1 + j, ACTIVE, OK);
            }
            REG(TSF) += 500000;
            command(31, TIMEOUT, OK);
            command(1, TIMEOUT, OK);
            break;
        }
    }
    puts("Live receive simulation passed. Both queue slots, saved peers, USB controls and shutdown verified.");
}
