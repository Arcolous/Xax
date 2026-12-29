// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// MT76x2 RAM listener. The ROM has already enumerated the device.
// Return mode retains only this adapter’s own descriptors through driver reset.
#include "usb.h"

// MediaTek SSUSB, see Linux drivers/usb/mtu3/mtu3_hw_regs.h.
enum {
    GPIO = 0x4001c0,
    EP_ISR = 0x402080, EP_CSR = 0x402100, RX_COUNT = 0x402108,
    FIFO = 0x402300, POWER = 0x404404, ENABLE = 0x404418,
    USB_INTR = 0x40441c, FRAME = 0x40443c,
    EP0 = 1, SETUP_END = 1 << 16,
    RX_READY = 1 << 16, SETUP = 1 << 17, TX_READY = 1 << 18,
    DATA_END = 1 << 19, DATA_IN = 1 << 20, SENT_STALL = 1 << 22,
    SEND_STALL = 1 << 25,
    SUSPEND = 1, RESUME = 2, RESET = 4, DISCONNECT = 32,
    BUS_EVENTS = SUSPEND | RESUME | RESET | DISCONNECT,
    DRIVE_RESUME = 4,
};

static uint32_t elapsed(uint32_t ticks)
{
    uint32_t start = xax_read32(FRAME);
    xax_delay(ticks);
    return (xax_read32(FRAME) - start) & 0x7ff;
}

void xax_usb_init(struct xax_usb *s, const struct sample *sample, uint32_t flags)
{
    s->sample = sample;
    xax_wake_disarm(&s->listener);
    s->ticks = 0;
    s->pulse_ms = s->suspends = s->resume_irqs = s->pulses = s->host_checks = 0;
    s->pending = s->self_powered = s->remote = s->suspended = s->released = false;
    s->handoff = flags == 4;
#ifdef XAX_WAKE_RX
    s->rebind.active = false;
    // The service defaults to continuous receive. Port and
    // one-cycle hardware checks retain the 15-second limit.
    s->rx.continuous = flags == 64;
    s->rx.wake = flags == 16 || s->rx.continuous;
    s->rx.return_only = flags == 32;
    s->rx.inspected = false;
    s->rx.enabled = flags == 8 || s->rx.wake || s->rx.return_only;
    if (s->rx.enabled) {
        s->handoff = true;
        s->rx.state = WAITING;
        s->rx.error = OK;
        s->rx.proofs = s->rx.stagnant = 0;
        s->rx.packets = s->rx.frames = s->rx.beacons = s->rx.last_size = 0;
        struct xax_rx_counts *c = &s->rx.counts;
        c->management = c->control = c->data = c->errors = 0;
        c->probes = c->associations = c->saved = c->addressed = 0;
        if (!s->rx.wake)
            xax_write32(USB_INTR, BUS_EVENTS);
    }
    if (!s->rx.wake)
        return;
#else
    if (flags != 1 && flags != 3)
        return;
    s->self_powered = (flags & 2) != 0;
#endif
    // Calibrate the exact loop against USB's 1 ms frame clock before
    // allowing suspend. Leave the MCU clock unchanged throughout the test.
    for (uint32_t ticks = 8192; ticks <= 524288; ticks *= 2) {
        uint32_t ms = elapsed(ticks);
        if (ms < 4)
            continue;
        uint32_t check = elapsed(ticks * 4);
        if (ms > 8 || check < 12 || check > 36)
            return;
        s->ticks = ticks;
        s->pulse_ms = (uint8_t)ms;
        xax_write32(USB_INTR, BUS_EVENTS);
        xax_write32(ENABLE, xax_read32(ENABLE) | BUS_EVENTS);
        return;
    }
}

static uint32_t check_radio(const struct xax_wake_radio *expected);

static void bus_events(struct xax_usb *s, bool released)
{
    const struct sample *sample = s->sample;
    uint32_t events = xax_read32(USB_INTR) & BUS_EVENTS;
    if (events)
        xax_write32(USB_INTR, events);
#ifdef XAX_WAKE_RX
    (void)released; // The physical button cannot trigger a live wake.
    if ((events & (RESET | DISCONNECT | RESUME)) ||
        ((events & SUSPEND) && s->suspends) ||
        // PM notifiers ran for nearly 12 s before Linux suspended USB
        // on the test host. Only the silent wait uses this deadline.
        (s->rx.state == WAITING && s->rx.proofs == 2 &&
         xax_read32(0x41111c) - s->rx.start >= 60000000))
        xax_rx_poll(s, true);
#endif
    if (events & (RESET | DISCONNECT)) {
        xax_usb_init(s, sample, 0);
        return;
    }
    if (events & RESUME) {
        xax_wake_disarm(&s->listener);
        if (s->suspended)
            ++s->resume_irqs;
        s->suspended = false;
    } else if (events & SUSPEND) {
        ++s->suspends;
        s->suspended = true;
        s->released = false;
#ifdef XAX_WAKE_RX
        // A host can suspend without authorizing remote wake. Stay
        // silent and allow a normal return to Linux on manual resume.
        if (!s->remote)
            xax_rx_poll(s, true);
        else
            xax_rx_begin(s, !check_radio(&sample->radio));
    }
    if (s->rx.state != ACTIVE)
        return;
    // Gate the pulse on a fresh transition from ACTIVE to MATCHED.
    // Any pending control transfer is host activity, even without RESUME.
    xax_rx_poll(s, !s->suspended || !s->remote || (xax_read32(EP_ISR) & (EP0 | SETUP_END)));
    if (s->rx.state != MATCHED)
        return;
#else
        xax_wake_suspend(&s->listener, &sample->radio, sample->policy[50], s->remote);
    }
    if (!s->suspended || !s->remote || s->pulses ||
        s->suspends != 2 || s->resume_irqs != 1 || s->host_checks != 1)
        return;
    // Require a fresh physical edge after a passive suspend/resume test.
    if (!s->released || released) {
        s->released = released;
        return;
    }
    s->released = false;
    // The button supplies a synthetic MT76 descriptor. The listener alone
    // decides whether it matches the closed beacon and saved sender.
    if (!xax_wake_mt76(&s->listener, sample->policy[50], sample->rx, sizeof(sample->rx)))
        return;
#endif
    // Wait over 5 ms of continuous idle. Any bus activity, including a
    // pending control request, cancels the attempt before touching POWER.
    uint32_t power = xax_read32(POWER);
    if ((power & DRIVE_RESUME) || elapsed(s->ticks * 4) != 0 ||
        (xax_read32(USB_INTR) & BUS_EVENTS) || (xax_read32(EP_ISR) & (EP0 | SETUP_END))) {
        xax_wake_disarm(&s->listener);
        return;
    }
    // Four delay loops took at least 12 frames in calibration. Account for
    // a partial initial frame when reporting the lower bound.
    if (!xax_wake_signal(&s->listener, s->suspended, s->remote, 11000))
        return;
    ++s->pulses;
    xax_write32(POWER, power | DRIVE_RESUME);
    xax_delay(s->ticks);
    xax_write32(POWER, power);
}

// MT_MCU_MEMMAP_WLAN plus the same offsets checked before upload. Return
// only a comparison result. Neither the host nor the data selects an address.
static uint32_t check_radio(const struct xax_wake_radio *expected)
{
    if (xax_read32(0x411004) != (expected->mac_ctrl & ~12u) ||
        (xax_read32(0x411200) & 3))
        return 1;
    if (xax_read32(0x41108c) != expected->bypass ||
        xax_read32(0x411114) != expected->beacon_time)
        return 2;
    for (unsigned i = 0; i < sizeof(expected->slot); i += 4) {
        uint32_t word = xax_read32(0x41c000 + i);
        for (unsigned b = 0; b < 4; ++b) {
            if ((uint8_t)word != expected->slot[i + b])
                return 3;
            word >>= 8;
        }
    }
    return 0;
}

static bool clock_request(const struct xax_usb *s, uint32_t tag)
{
#ifdef XAX_WAKE_RX
    // Two fixed tags expose USB event counters before and after port wake.
    if (s->rx.wake && (tag == 0x62490000 || tag == 0x30270000))
        return false;
#else
    (void)tag;
#endif
    return s->handoff;
}

#ifdef XAX_WAKE_RX
// Return to the receiver bootloader. The host
// can read just three fixed controls. No request supplies a boot address.
static bool return_request(struct xax_usb *s, uint32_t request, uint32_t size_index,
                           uint32_t ctrl)
{
    enum { STRAP = 0x400200, CONFIG = 0x400204, RESET_CTRL = 0x40020c };
    struct xax_rx *r = &s->rx;
    bool stopped = r->wake && !s->remote && !s->suspended &&
                   (r->state == MATCHED || r->state == TIMEOUT || r->state == CANCELED);
    if ((!stopped && !(r->return_only && r->state == WAITING)) ||
        r->proofs != 2 || check_radio(&s->sample->radio))
        return false;
    uint32_t strap = xax_read32(STRAP);
    uint32_t config = xax_read32(CONFIG);
    uint32_t reset = xax_read32(RESET_CTRL);
    if (request == 0x524f5ac0 && size_index == 0x104158) {
        r->inspected = true;
        xax_write32(EP_CSR, ctrl | SETUP | DATA_IN);
        xax_write32(FIFO, 0x06584158);
        xax_write32(FIFO, strap);
        xax_write32(FIFO, config);
        xax_write32(FIFO, reset);
        xax_write32(EP_CSR, ctrl | DATA_IN | TX_READY);
        s->pending = true;
        return true;
    }
    uint32_t power = xax_read32(POWER);
    if (request != 0x52535a40 || size_index != 0x4158 || !r->inspected ||
        (power & 0x65) != 0x61 || strap != 1 || config != 0x6801 || reset != 0x100 ||
        (xax_read32(USB_INTR) & BUS_EVENTS) || !xax_rx_quiesce())
        return false;
    r->state = CANCELED;
    s->ticks = 0;
    s->rebind.active = true;
    s->rebind.remaining = 0;
    s->rebind.reset = s->rebind.addressed = s->rebind.configured = false;
    xax_write32(EP_CSR, ctrl | SETUP | DATA_END);
    return true;
}

// The stock loader loses its high-speed descriptor on an MCU-only reset.
// Keep the original descriptors through Linux's USB reset. Hand control to
// the loader only after Linux restores the same configuration.
static void descriptor_packet(struct xax_usb *s, uint32_t ctrl)
{
    struct xax_rebind *b = &s->rebind;
    const volatile uint8_t *p = b->next;
    unsigned size = b->remaining > 64 ? 64 : b->remaining;
    b->next += size;
    b->remaining -= size;
    // The configuration begins at byte 18. Never make unaligned word loads.
    for (; size >= 4; size -= 4, p += 4)
        xax_write32(FIFO, p[0] | (p[1] << 8) | (p[2] << 16) | ((uint32_t)p[3] << 24));
    if (size >= 2) {
        xax_write16(FIFO, p[0] | (p[1] << 8));
        size -= 2;
        p += 2;
    }
    if (size)
        xax_write8(FIFO, p[0]);
    xax_write32(EP_CSR, ctrl | DATA_IN | TX_READY);
    s->pending = true;
}

static bool rebind_setup(struct xax_usb *s, uint32_t request, uint32_t size_index, uint32_t ctrl)
{
    enum { DEVICE_CONF = 0x402800, RESET_CTRL = 0x40020c };
    struct xax_rebind *b = &s->rebind;
    uint32_t link = xax_read32(DEVICE_CONF);
    if ((link & 7) != 3)
        return false;
    if ((request & 0xffff) == 0x0680 && size_index >> 16) {
        unsigned offset, length;
        uint16_t index = size_index;
        switch (request >> 16) {
        case 0x0100: offset = 0; length = 18; break;
        case 0x0200: offset = 18; length = 74; break;
        case 0x0f00: offset = 92; length = 12; break;
        case 0x0300: offset = 104; length = 4; break;
        case 0x0303: offset = 108; length = 14; break;
        default: return false;
        }
        if (index != (offset == 108 ? 0x409 : 0))
            return false;
        unsigned requested = size_index >> 16;
        b->next = xax_descriptors + offset;
        b->remaining = requested < length ? requested : length;
        xax_write32(EP_CSR, ctrl | SETUP | DATA_IN);
        descriptor_packet(s, ctrl);
        return true;
    }
    if (!b->reset || size_index)
        return false;
    if ((request & 0xffff) == 0x0500 && (request >> 16) && (request >> 16) <= 127) {
        xax_write32(DEVICE_CONF, (link & ~0x7f000000u) | ((request >> 16) << 24));
        b->addressed = true;
        b->configured = false;
        xax_write32(EP_CSR, ctrl | SETUP | DATA_END);
        return true;
    }
    if (request != 0x10900 || !b->addressed || !b->configured ||
        xax_read32(RESET_CTRL) != 0x100 || xax_read32(0x411004) ||
        xax_read32(0x4109c4) != 0x40000040)
        return false;
    b->reset = false;
    xax_write32(0x4109c4, 0);
    xax_write32(0x410800, 0);
    xax_write32(RESET_CTRL, 0x110);
    xax_delay(64);
    xax_write32(RESET_CTRL, 0x100);
    xax_write32(EP_CSR, ctrl | SETUP | DATA_END);
    xax_delay(2048);
    xax_write32(RESET_CTRL, 0x300);
    return true;
}
#endif

static bool setup(struct xax_usb *s, bool released, uint32_t ctrl)
{
    if (xax_read32(RX_COUNT) != 8)
        return false;
    uint32_t request = xax_read32(FIFO);
    uint32_t size_index = xax_read32(FIFO);
#ifdef XAX_WAKE_RX
    if (s->rebind.active)
        return rebind_setup(s, request, size_index, ctrl);
#endif
    if ((request & 0xffff) == 0x58c0 && size_index == 0x00104158) {
        uint32_t tag = request & 0xffff0000u;
        uint32_t result = ((uint32_t)s->host_checks << 8) | !released;
        uint32_t detail = s->suspends | ((uint32_t)s->resume_irqs << 8) |
                          ((uint32_t)s->pulses << 16) | ((uint32_t)s->pulse_ms << 24);
        if (clock_request(s, tag)) {
            result = check_radio(&s->sample->radio);
            detail = xax_read32(0x41111c); // TSF low word in microseconds
#ifdef XAX_WAKE_RX
            if (s->rx.enabled && s->rx.state == WAITING) {
                uint32_t expected = s->rx.proofs == 0 ? 0x190a : 0x62b5;
                if (!result && (tag >> 16) == expected && s->rx.proofs < 2)
                    ++s->rx.proofs;
                else
                    s->rx.proofs = 0;
                if (s->rx.wake && s->rx.proofs == 2)
                    s->rx.start = detail; // Bound the wait for actual USB suspend.
            }
#endif
        }
        xax_write32(EP_CSR, ctrl | SETUP | DATA_IN);
        xax_write32(FIFO, clock_request(s, tag) ? 0x02584158 : 0x01584158);
        xax_write32(FIFO, tag | result);
        xax_write32(FIFO, xax_read32(FRAME));
        xax_write32(FIFO, detail);
#ifdef XAX_WAKE_RX
    } else if (s->rx.return_only || (s->rx.wake && (request & 0xff00) == 0x5a00)) {
        return return_request(s, request, size_index, ctrl);
    } else if (s->rx.enabled && (request & 0xffff) == 0x59c0 && size_index == 0x00104158) {
        uint16_t tag = request >> 16;
        const struct xax_rx *r = &s->rx;
        if (!r->wake && tag == 1 && r->state == WAITING)
            xax_rx_begin(s, !check_radio(&s->sample->radio));
        xax_rx_command(s, tag);
        xax_write32(EP_CSR, ctrl | SETUP | DATA_IN);
        bool summary = tag == 0xfffe && r->state == TIMEOUT;
        bool stats = tag == 0xfffd && r->state == TIMEOUT;
        xax_write32(FIFO, stats ? 0x05584158 : summary ? 0x04584158 : 0x03584158);
        xax_write32(FIFO, ((uint32_t)tag << 16) | (r->error << 8) | r->state);
        if (stats) {
            xax_write32(FIFO, r->stat0);
            xax_write32(FIFO, r->stat2);
        } else if (summary) {
            const struct xax_rx_counts *c = &r->counts;
            xax_write32(FIFO, c->management | (c->control << 8) |
                        (c->data << 16) | ((uint32_t)c->errors << 24));
            xax_write32(FIFO, c->probes | (c->associations << 8) |
                        (c->saved << 16) | ((uint32_t)c->addressed << 24));
        } else {
            xax_write32(FIFO, ((uint32_t)r->frames << 16) | r->packets);
            xax_write32(FIFO, ((uint32_t)r->last_size << 16) | r->beacons);
        }
#endif
    } else if (s->ticks && request == 0x80 && size_index == 0x20000) {
        // Linux checks GET_STATUS in finish_port_resume. Count once per
        // suspend, independently of the device's resume interrupt.
        if (s->host_checks + 1 == s->suspends)
            ++s->host_checks;
        xax_write32(EP_CSR, ctrl | SETUP | DATA_IN);
        xax_write16(FIFO, s->self_powered | (s->remote << 1));
    } else if (s->ticks && !size_index &&
               (request == 0x10100 || request == 0x10300)) {
        // CLEAR/SET_FEATURE(DEVICE_REMOTE_WAKEUP), device recipient only.
#ifdef XAX_WAKE_RX
        if (request == 0x10300) {
            if (!s->rx.wake || s->rx.state != WAITING || s->rx.proofs != 2 || s->suspends)
                return false;
            s->remote = true;
        } else {
            if (s->remote)
                xax_rx_poll(s, true);
            s->remote = false;
        }
#else
        s->remote = request == 0x10300;
        if (s->remote) {
            const struct sample *sample = s->sample;
            if (!xax_wake_prepare(&s->listener, sample->policy, sizeof(sample->policy))) {
                s->remote = false;
                return false;
            }
        } else {
            xax_wake_disarm(&s->listener);
        }
#endif
        xax_write32(EP_CSR, ctrl | SETUP | DATA_END);
        return true;
    } else {
        return false;
    }
    xax_write32(EP_CSR, ctrl | DATA_IN | TX_READY);
    s->pending = true;
    return true;
}

void xax_usb_poll(struct xax_usb *s, bool released)
{
#ifdef XAX_WAKE_RX
    if (s->rebind.active && (xax_read32(USB_INTR) & RESET)) {
        xax_write32(USB_INTR, RESET);
        s->rebind.reset = true;
        s->rebind.addressed = s->rebind.configured = s->pending = false;
        s->rebind.remaining = 0;
        xax_write32(EP_CSR, 64);
    } else if (s->rx.enabled && !s->rx.wake)
        xax_rx_poll(s, (xax_read32(USB_INTR) & BUS_EVENTS) != 0);
#endif
    if (s->ticks)
        bus_events(s, released);
    uint32_t events = xax_read32(EP_ISR) & (EP0 | SETUP_END);
    if (!events)
        return;
    xax_write32(EP_ISR, events);
    uint32_t csr = xax_read32(EP_CSR);
    // The ready and sent-stall flags are write-one-to-clear.
    uint32_t ctrl = csr & ~(RX_READY | SETUP | SENT_STALL | SEND_STALL);
    if (csr & SENT_STALL)
        xax_write32(EP_CSR, ctrl | SENT_STALL);
    if (events & SETUP_END)
        s->pending = false;
    if (csr & SETUP) {
#ifdef XAX_WAKE_RX
        s->rebind.remaining = 0;
        if (s->rebind.active)
            ctrl &= ~(DATA_IN | DATA_END | TX_READY);
#endif
        s->pending = false;
        if (s->suspended)
            xax_wake_disarm(&s->listener);
        s->suspended = false;
        if (!setup(s, released, ctrl))
            xax_write32(EP_CSR, ctrl | SETUP | SEND_STALL);
    } else if (s->pending && !(csr & TX_READY)) {
#ifdef XAX_WAKE_RX
        if (s->rebind.active && s->rebind.remaining) {
            descriptor_packet(s, ctrl);
            return;
        }
        if (s->rebind.active && s->rebind.addressed && s->rebind.next == xax_descriptors + 92)
            s->rebind.configured = true;
#endif
        xax_write32(EP_CSR, ctrl | DATA_END);
        s->pending = false;
    }
}

void xax_usb_run(const struct sample *sample, uint32_t flags)
{
    struct xax_usb state;
    xax_usb_init(&state, sample, flags);
    uint32_t last = 0;
    for (;;) {
        xax_delay(2048);
        bool released = (xax_read32(GPIO) & (1 << 11)) != 0;
        xax_usb_poll(&state, released);
        uint32_t pattern = state.suspended ? 0x00ffffff : released ? 0x3232ffff : 0;
        if (last != pattern)
            xax_light(pattern);
        last = pattern;
    }
}
