// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

#include "listener.h"
#ifdef XAX_WAKE_RX
#include "rx.h"
#endif

enum { SOURCE = 10, BSSID = 16, CHANNEL = 50 };
enum { OFF, PREPARED, LISTENING, PENDING };
_Static_assert(sizeof(struct xax_wake) == 154, "check the host listener layout");
_Static_assert(sizeof(struct xax_wake_radio) == 96, "check the host radio layout");

// Byte loads also support unaligned RX buffers on the radio MCU.
static bool same(const uint8_t *a, const uint8_t *b)
{
    for (unsigned i = 0; i < 6; ++i)
        if (a[i] != b[i])
            return false;
    return true;
}

static bool usable(const uint8_t *addr)
{
    static const uint8_t zero[6] = {0};
    return !(addr[0] & 1) && !same(addr, zero);
}

static bool known(const struct xax_wake *state, const uint8_t *addr)
{
    for (unsigned i = 0; i < state->count; ++i)
        if (same(state->peers[i], addr))
            return true;
    return false;
}

#ifdef XAX_WAKE_RX
// Diagnostic counts only. No frame bytes or addresses leave the dongle.
static void count(uint8_t *value)
{
    if (*value != UINT8_MAX)
        ++*value;
}

void xax_rx_count(struct xax_rx_counts *stats, const struct xax_wake *state,
                  const uint8_t *rx, unsigned len)
{
    const uint8_t *frame = rx + 32;
    if ((rx[0] & 8) || (rx[1] & 7)) {
        count(&stats->errors);
        return;
    }
    if (len < 10)
        return;
    if (same(frame + 4, state->beacon + SOURCE))
        count(&stats->addressed);
    if (len >= 16 && known(state, frame + SOURCE))
        count(&stats->saved);
    switch (frame[0] & 15) {
    case 0:
        count(&stats->management);
        if (frame[0] == 0x40)
            count(&stats->probes);
        if (frame[0] == 0)
            count(&stats->associations);
        break;
    case 4: count(&stats->control); break;
    case 8: count(&stats->data); break;
    }
}
#endif

void xax_wake_disarm(struct xax_wake *state)
{
    state->phase = OFF;
    state->count = 0;
}

bool xax_wake_prepare(struct xax_wake *state, const uint8_t *policy, size_t size)
{
    xax_wake_disarm(state);
    if (!policy || size < XAX_WAKE_BEACON + 6 ||
        size > XAX_WAKE_BEACON + XAX_WAKE_PEERS * 6)
        return false;

    // Only the two copies of the AP address and the channel may vary in
    // wire::beacon_frame. In particular, pairing and the SSID stay empty.
    static const uint8_t closed[XAX_WAKE_BEACON] = {
        [0] = 0x80, [4] = 255, 255, 255, 255, 255, 255,
        [32] = 100, 0, 0x31, 0xc6,
        [38] = 221, 16, 0, 0x50, 0xf2, 0x11, 1, 16, 0, 0xa5, 0x30, 0x99,
    };
    if (!usable(policy + SOURCE) || !same(policy + SOURCE, policy + BSSID) ||
        !policy[CHANNEL])
        return false;

    for (unsigned i = 0; i < XAX_WAKE_BEACON; ++i) {
        if ((i < SOURCE || i >= BSSID + 6) && i != CHANNEL && policy[i] != closed[i])
            return false;
        state->beacon[i] = policy[i];
    }
    for (size_t offset = XAX_WAKE_BEACON; offset < size; offset += 6) {
        const uint8_t *addr = policy + offset;
        if (size - offset < 6 || !usable(addr) || same(addr, policy + SOURCE) ||
            known(state, addr)) {
            xax_wake_disarm(state);
            return false;
        }
        for (unsigned i = 0; i < 6; ++i)
            state->peers[state->count][i] = addr[i];
        ++state->count;
    }
    state->phase = PREPARED;
    return true;
}

static bool active_beacon(const struct xax_wake *state, const struct xax_wake_radio *radio)
{
    // mt76x02_regs.h: TX/RX running, no reset, only slot zero selected,
    // TSF, TBTT and AP beacon transmission enabled at 100 TU.
    if ((radio->mac_ctrl & 0xf) != 0xc || (radio->bypass & 0xffff) != 0xff7f ||
        (radio->beacon_time & 0x1fffff) != 0x1f0640)
        return false;

    // Linux adds an empty TIM (DTIM count 0, period 1) after BEACON_HEAD.
    // Check the hardware timestamp and sequence flags, leave the PHY rate
    // chosen by mt76 alone. The last two SRAM bytes are word padding.
    static const uint8_t tim[] = {5, 4, 0, 1, 0, 0};
    const uint8_t *txwi = radio->slot;
    if (txwi[0] != 8 || txwi[4] != 2 || txwi[5] != 0xff ||
        txwi[6] != XAX_WAKE_BEACON + sizeof(tim) || txwi[7])
        return false;
    const uint8_t *beacon = txwi + 20;
    for (unsigned i = 0; i < XAX_WAKE_BEACON; ++i)
        if (beacon[i] != state->beacon[i])
            return false;
    return same(beacon + XAX_WAKE_BEACON, tim);
}

bool xax_wake_suspend(struct xax_wake *state, const struct xax_wake_radio *radio,
                      uint8_t channel, bool remote_enabled)
{
    if (state->phase != PREPARED || !remote_enabled || !radio ||
        channel != state->beacon[CHANNEL] || !active_beacon(state, radio)) {
        xax_wake_disarm(state);
        return false;
    }
    state->phase = LISTENING;
    return true;
}

bool xax_wake_receive(struct xax_wake *state, uint8_t channel, bool fcs_ok,
                      const uint8_t *frame, size_t size)
{
    if (state->phase != LISTENING || channel != state->beacon[CHANNEL] ||
        !fcs_ok || !frame || size < 28)
        return false;

    // Association request, complete 24-byte header and four fixed fields.
    // Allow retry and power management. Reject fragmentation and DS traffic.
    if (frame[0] != 0 || (frame[1] & ~0x18u) || (frame[22] & 0x0f))
        return false;
    if (!same(frame + 4, state->beacon + SOURCE) ||
        !same(frame + BSSID, state->beacon + BSSID) || !known(state, frame + SOURCE))
        return false;

    state->phase = PENDING;
    return true;
}

bool xax_wake_mt76(struct xax_wake *state, uint8_t channel,
                   const uint8_t *rx, size_t size)
{
    // MT76x2 RXINFO + RXWI. Reject fragmented frames and CRC/ICV/MIC errors.
    if (!rx || size < 32 || (rx[0] & 8) || (rx[1] & 7))
        return false;
    size_t len = rx[6] | ((size_t)(rx[7] & 0x3f) << 8);
    return len <= size - 32 && xax_wake_receive(state, channel, true, rx + 32, len);
}

bool xax_wake_signal(struct xax_wake *state, bool suspended, bool remote_enabled,
                     uint32_t idle_us)
{
    if (!suspended || !remote_enabled) {
        xax_wake_disarm(state);
        return false;
    }
    // USB 2.0 section 7.1.7.7 requires five continuous milliseconds of bus
    // idle before a device can drive resume. Keep an early match pending.
    if (state->phase != PENDING || idle_us < 5000)
        return false;
    xax_wake_disarm(state);
    return true;
}
