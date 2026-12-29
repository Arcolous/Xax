// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

#ifndef XAX_WAKE_LISTENER_H
#define XAX_WAKE_LISTENER_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define XAX_WAKE_BEACON 56
#define XAX_WAKE_PEERS 16

// Zero-initialize once. Serialize the USB, radio and timer events.
struct xax_wake {
    uint8_t beacon[XAX_WAKE_BEACON];
    uint8_t peers[XAX_WAKE_PEERS][6];
    uint8_t count;
    uint8_t phase;
};

// Stable snapshot after the driver has stopped updating beacon SRAM.
// Slot zero contains a 20-byte TXWI, the beacon and TIM, rounded to words.
struct xax_wake_radio {
    uint32_t mac_ctrl;
    uint32_t bypass;
    uint32_t beacon_time;
    uint8_t slot[84];
};

// While awake, stage the closed Xax beacon followed by saved addresses.
bool xax_wake_prepare(struct xax_wake *state, const uint8_t *policy, size_t size);
// On USB suspend, check the actual radio and DEVICE_REMOTE_WAKEUP feature.
// The runtime must keep this AP on its authorized channel until disarm.
bool xax_wake_suspend(struct xax_wake *state, const struct xax_wake_radio *radio,
                      uint8_t channel, bool remote_enabled);
// Cancel on resume, reset, deconfiguration, loss of radio or authorization.
void xax_wake_disarm(struct xax_wake *state);

// A match queues one request. Supply a complete 802.11 frame without FCS,
// or RXINFO and RXWI followed by the frame, without the USB wrapper.
bool xax_wake_receive(struct xax_wake *state, uint8_t channel, bool fcs_ok,
                      const uint8_t *frame, size_t size);
bool xax_wake_mt76(struct xax_wake *state, uint8_t channel,
                   const uint8_t *rx, size_t size);

// After a match, check again at 5 ms of continuous USB bus idle if needed.
// Only a true result authorizes the USB controller to issue a resume pulse.
bool xax_wake_signal(struct xax_wake *state, bool suspended, bool remote_enabled,
                     uint32_t idle_us);

#endif
