// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// One wake per suspend. Only the Linux-programmed beacon may run.
// No CPU transmit queue or association response.
#include "usb.h"

enum {
    PSE = 0x410800, PARAM = 0x410804, CSO = 0x410808, ROUTE = 0x41080c,
    FCE_810 = 0x410810, FLOW = 0x410824,
    UPLOAD = 0x4109a0, RX = 0x4109b0,
    PDMA = 0x4109c4, MAC = 0x411004, TSF = 0x41111c, BEACONS = 0x41170c,
    RX_STAT_0 = 0x411700, RX_STAT_2 = 0x411708,
    HOST_ROUTE = 0x03ff0223, UPLOAD_ROUTE = HOST_ROUTE | (1 << 4),
    MCU_ROUTE = (HOST_ROUTE & ~(3 << 24)) | (1 << 24),
    LINUX_PARAM = 0x00154f0f, LINUX_CSO = 0x200, LINUX_FLOW = 0x60401c18,
    DMA_OFF = 0x40000040, DMA_IN = DMA_OFF | 4, BUSY = 10,
    RING = 0x111000, BUFFERS = 0x112000, CAPACITY = 4096,
    WINDOW_US = 15000000, HEARTBEAT_US = 1000000,
};

uint8_t xax_packets[2][CAPACITY] __attribute__((section(".packets"), aligned(32)));

static bool halt_dma(void)
{
    xax_write32(PDMA, DMA_OFF);
    for (unsigned i = 0; i < 1024; ++i)
        if (xax_read32(PDMA) == DMA_OFF)
            return true;
    return false;
}

// A quiet handoff still has the upload queue. After a listening window
// the receive DMA must already be stopped and the host route restored.
bool xax_rx_quiesce(void)
{
    if (xax_read32(MAC) || xax_read32(PSE) != 5)
        return false;
    uint32_t dma = xax_read32(PDMA);
    return dma == 0x44 ? halt_dma() : dma == DMA_OFF && xax_read32(ROUTE) == HOST_ROUTE;
}

// The TSF low word wraps every ~72 minutes. Keep the health check
// relative to the last beacon and keep counters diagnostic only.
static void beacons(struct xax_rx *r, uint32_t now)
{
    uint32_t count = xax_read32(BEACONS) >> 16;
    if (count) {
        r->last_beacon = now;
        count += r->beacons;
        r->beacons = count > UINT16_MAX ? UINT16_MAX : count;
    }
}

static void finish(struct xax_usb *s, enum xax_rx_state state, enum xax_rx_error error)
{
    struct xax_rx *r = &s->rx;
    if (r->state == ACTIVE) {
        xax_write32(MAC, 0);
        if (xax_read32(MAC) != 0)
            error = STILL_RUNNING;
        if (!halt_dma() && !error)
            error = DMA_BUSY;
        xax_write32(ROUTE, HOST_ROUTE);
        beacons(r, r->last_poll);
        r->stat0 = xax_read32(RX_STAT_0);
        r->stat2 = xax_read32(RX_STAT_2);
    }
    r->state = error ? FAULT : state;
    r->error = error;
    // Only a clean shutdown may leave a pending match for the USB handler.
    if (!r->wake || r->state != MATCHED)
        xax_wake_disarm(&s->listener);
}

// Two 16-byte descriptors. Publish ownership last, before ringing the
// doorbell. Every xax_write32 includes a data synchronization barrier.
static void post(unsigned index, bool recycle)
{
    uint32_t desc = RING + index * 16;
    xax_write32(desc, BUFFERS + index * CAPACITY);
    xax_write32(desc + 8, 0);
    xax_write32(desc + 12, 0);
    xax_write32(desc + 4, (CAPACITY << 16) | (recycle ? 0x40000000u : 0));
}

static bool prepare(struct xax_usb *s)
{
    uint8_t policy[XAX_WAKE_BEACON + 6 * XAX_WAKE_PEERS];
    uint32_t count = xax_profile.count;
    if (!count || count > XAX_WAKE_PEERS)
        return false;
    for (unsigned i = 0; i < XAX_WAKE_BEACON; ++i)
        policy[i] = s->sample->policy[i];
    for (unsigned i = 0; i < count; ++i)
        for (unsigned j = 0; j < 6; ++j)
            policy[XAX_WAKE_BEACON + 6 * i + j] = xax_profile.peers[i][j];
    // Only the awake receive check simulates USB permission.
    bool authorized = !s->rx.wake || (s->suspended && s->remote && s->ticks &&
                                     s->suspends == 1 && !s->pulses);
    return xax_wake_prepare(&s->listener, policy, XAX_WAKE_BEACON + 6 * count) &&
           xax_wake_suspend(&s->listener, &s->sample->radio, policy[50], authorized);
}

static enum xax_rx_error start(struct xax_usb *s)
{
    struct xax_rx *r = &s->rx;
    if (!prepare(s))
        return BAD_PROFILE;
    if (s->sample->radio.mac_ctrl != 12 || xax_read32(MAC) != 0)
        return BAD_RADIO;
    if (xax_read32(ROUTE) != UPLOAD_ROUTE || xax_read32(PSE) != 5 ||
        xax_read32(CSO) != LINUX_CSO || xax_read32(FCE_810) != 0x1fff ||
        xax_read32(PARAM) != 0xf6154f0fu || xax_read32(FLOW) != 0x60402c28)
        return BAD_ROUTE;
    if (!halt_dma())
        return DMA_BUSY;

    // The upload used queue 0. Leave it empty and never enable outbound
    // DMA. Queue 1 gets fresh storage, independent of Linux's old rings.
    uint32_t upload = xax_read32(UPLOAD + 12);
    if (upload > 1)
        return BAD_QUEUE;
    xax_write32(UPLOAD + 8, upload);
    post(0, false);
    post(1, false);
    xax_write32(RX, RING);
    xax_write32(RX + 4, 2);
    uint32_t producer = xax_read32(RX + 12);
    if (producer > 1 || xax_read32(RX) != RING || xax_read32(RX + 4) != 2)
        return BAD_QUEUE;
    r->consumer = producer;
    xax_write32(RX + 8, producer ^ 1);
    // Restore the packet format selected by mt76x2u, changing only the
    // destination from the host to the receiver's processor.
    xax_write32(PARAM, LINUX_PARAM);
    xax_write32(FLOW, LINUX_FLOW);
    // On the original adapter the upload leaves 0x810 at 0x1fff. Restoring
    // the measured Linux value admits management frames to the local ring.
    xax_write32(FCE_810, 0);
    if (xax_read32(FCE_810) != 0)
        return BAD_ROUTE;
    xax_write32(ROUTE, MCU_ROUTE);
    xax_write32(PDMA, DMA_IN);
    r->state = ACTIVE; // All subsequent errors must shut the paths down.
    if ((xax_read32(PDMA) & ~BUSY) != DMA_IN || xax_read32(ROUTE) != MCU_ROUTE ||
        xax_read32(PSE) != 5 || xax_read32(PARAM) != LINUX_PARAM ||
        xax_read32(FLOW) != LINUX_FLOW)
        return BAD_ROUTE;
    // Clear pre-handoff MAC statistics while transmission and reception
    // are still off. No access to Linux's counters while the driver owns it.
    xax_read32(RX_STAT_0);
    xax_read32(RX_STAT_2);
    xax_read32(BEACONS);
    r->last_beacon = r->last_host = r->last_poll = r->start = xax_read32(TSF);
    xax_write32(MAC, 12);
    return xax_read32(MAC) == 12 ? OK : BAD_RADIO;
}

void xax_rx_begin(struct xax_usb *s, bool verified)
{
    if (s->rx.state != WAITING || s->rx.return_only)
        return;
    enum xax_rx_error error = verified && s->rx.proofs == 2 ? start(s) : BAD_RADIO;
    if (error)
        finish(s, FAULT, error);
}

void xax_rx_command(struct xax_usb *s, uint16_t tag)
{
    struct xax_rx *r = &s->rx;
    if (tag == 0xffff && (r->state == WAITING || r->state == ACTIVE)) {
        finish(s, CANCELED, OK);
    } else if (!r->wake && r->state == ACTIVE && tag > 1) {
        r->last_host = r->last_poll;
    }
}

void xax_rx_poll(struct xax_usb *s, bool interrupted)
{
    struct xax_rx *r = &s->rx;
    if (r->state != ACTIVE && r->state != WAITING)
        return;
    if (interrupted) {
        finish(s, CANCELED, OK);
        return;
    }
    if (r->state != ACTIVE)
        return;
    uint32_t now = xax_read32(TSF);
    if (!r->continuous && now - r->start >= WINDOW_US) {
        finish(s, TIMEOUT, OK);
        return;
    }
    // The USB host must remain silent throughout suspend.
    if (!r->wake && now - r->last_host >= HEARTBEAT_US) {
        finish(s, FAULT, HOST_LOST);
        return;
    }
    if (now != r->last_poll)
        r->stagnant = 0;
    else if (++r->stagnant >= 4096) {
        finish(s, FAULT, CLOCK_STUCK);
        return;
    }
    r->last_poll = now;
    beacons(r, now);
    if (now - r->last_beacon >= 500000 && (r->continuous || !r->beacons)) {
        finish(s, FAULT, NO_BEACONS);
        return;
    }

    unsigned index = r->consumer;
    uint32_t producer = xax_read32(RX + 12);
    if (producer > 1) {
        finish(s, FAULT, BAD_QUEUE);
        return;
    }
    if (producer == index)
        return;
    uint32_t desc = RING + index * 16;
    uint32_t status = xax_read32(desc + 4);
    if (!(status & 0x80000000u))
        return;
    if (xax_read32(desc) != BUFFERS + index * CAPACITY) {
        finish(s, FAULT, BAD_POINTER);
        return;
    }
    r->last_size = (status >> 16) & 0x3fff;
    if (!r->last_size || r->last_size > CAPACITY) {
        finish(s, FAULT, BAD_LENGTH);
        return;
    }
    if (r->packets < UINT16_MAX)
        ++r->packets;
    const uint8_t *p = xax_packets[index];
    if (!(xax_read32(desc + 12) & 0xc0000000u) && r->last_size >= 32) {
        unsigned len = p[6] | ((p[7] & 63u) << 8);
        if (len >= 10 && len + 32 <= r->last_size) {
            if (r->frames < UINT16_MAX)
                ++r->frames;
            xax_rx_count(&r->counts, &s->listener, p, len);
        }
        if (xax_wake_mt76(&s->listener, s->sample->policy[50], p, r->last_size)) {
            finish(s, MATCHED, OK);
            return;
        }
    }
    post(index, true);
    xax_write32(RX + 8, index);
    r->consumer ^= 1;
}
