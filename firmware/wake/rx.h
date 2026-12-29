// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

#ifndef XAX_WAKE_RX_H
#define XAX_WAKE_RX_H

#include "listener.h"

// The linker places these immediately after the constants and above the
// stack respectively. No address in a USB request or descriptor is followed.
struct xax_rx_profile {
    uint32_t count;
    uint8_t peers[XAX_WAKE_PEERS][6];
};
extern const struct xax_rx_profile xax_profile;
extern uint8_t xax_packets[2][4096];

enum xax_rx_state { WAITING, ACTIVE, MATCHED, TIMEOUT, CANCELED, FAULT };
enum xax_rx_error {
    OK, BAD_PROFILE, BAD_RADIO, BAD_ROUTE, DMA_BUSY, BAD_QUEUE, BAD_POINTER,
    BAD_LENGTH, HOST_LOST, CLOCK_STUCK, STILL_RUNNING, NO_BEACONS
};
struct xax_rx_counts {
    uint8_t management, control, data, errors;
    uint8_t probes, associations, saved, addressed;
};
struct xax_rx {
    enum xax_rx_state state;
    enum xax_rx_error error;
    uint32_t start, last_poll, last_host, last_beacon, stagnant;
    uint32_t stat0, stat2;
    uint16_t packets, frames, beacons, last_size;
    uint8_t consumer, proofs;
    bool enabled, wake, continuous, return_only, inspected;
    // The NDS32 compiler packs each group of four counters into one
    // word when replying over USB. Keep both loads naturally aligned.
    _Alignas(uint32_t) struct xax_rx_counts counts;
};

struct xax_usb;
void xax_rx_begin(struct xax_usb *s, bool verified);
bool xax_rx_quiesce(void);
void xax_rx_poll(struct xax_usb *s, bool interrupted);
void xax_rx_command(struct xax_usb *s, uint16_t tag);
void xax_rx_count(struct xax_rx_counts *counts, const struct xax_wake *listener,
                  const uint8_t *rx, unsigned len);

#endif
