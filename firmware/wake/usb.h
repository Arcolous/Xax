// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

#ifndef XAX_WAKE_USB_H
#define XAX_WAKE_USB_H

#include "listener.h"
#ifdef XAX_WAKE_RX
#include "rx.h"

struct xax_rebind {
    bool active, reset, addressed, configured;
    const uint8_t *next;
    uint8_t remaining;
};
extern const uint8_t xax_descriptors[124];
void xax_write8(uint32_t addr, uint8_t value);
#endif

// The boot self-test always uses a synthetic receive input. Handoff checks
// supply a beacon captured from this receiver before disabling TX and RX.
struct sample {
    struct xax_wake_radio radio;
    uint8_t policy[XAX_WAKE_BEACON + 6];
    uint8_t rx[32 + 38];
};
_Static_assert(sizeof(struct sample) == 228, "check the host sample layout");

// Cleared at boot. Wake modes calibrate a resume pulse before USB suspend.
struct xax_usb {
    uint32_t ticks;
    uint8_t pulse_ms, suspends, resume_irqs, pulses, host_checks;
    bool pending, self_powered, remote, suspended, released, handoff;
    const struct sample *sample;
    struct xax_wake listener;
#ifdef XAX_WAKE_RX
    struct xax_rx rx;
    struct xax_rebind rebind;
#endif
};

uint32_t xax_read32(uint32_t addr);
void xax_write32(uint32_t addr, uint32_t value);
void xax_write16(uint32_t addr, uint32_t value);
void xax_delay(uint32_t ticks);
void xax_light(uint32_t pattern);

uint32_t xax_wake_selftest(const struct sample *sample);
void xax_usb_init(struct xax_usb *state, const struct sample *sample, uint32_t flags);
void xax_usb_poll(struct xax_usb *state, bool released);
void xax_usb_run(const struct sample *sample, uint32_t flags);

#endif
