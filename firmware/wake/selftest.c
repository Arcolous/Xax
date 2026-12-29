// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

// RAM-only receiver bring-up. The host supplies synthetic traffic in DLM.
// All suspend and wake decisions are local. No peripheral access here.
#include "usb.h"

// Zero indicates success. Nonzero values identify the failed check.
uint32_t xax_wake_selftest(const struct sample *sample)
{
    struct xax_wake state;
    const uint8_t *policy = sample->policy;
    const uint8_t channel = policy[50];
    const uint8_t *rx = sample->rx;

    if (!xax_wake_prepare(&state, policy, sizeof(sample->policy)))
        return 1;
    if (xax_wake_suspend(&state, &sample->radio, channel, false) ||
        xax_wake_mt76(&state, channel, rx, sizeof(sample->rx)))
        return 2;
    if (!xax_wake_prepare(&state, policy, sizeof(sample->policy)) ||
        !xax_wake_suspend(&state, &sample->radio, channel, true))
        return 3;
    if (xax_wake_mt76(&state, channel, rx, sizeof(sample->rx) - 1) ||
        xax_wake_signal(&state, true, true, 5000))
        return 4;
    if (!xax_wake_mt76(&state, channel, rx, sizeof(sample->rx)) ||
        xax_wake_mt76(&state, channel, rx, sizeof(sample->rx)))
        return 5;
    if (xax_wake_signal(&state, true, true, 4999) ||
        !xax_wake_signal(&state, true, true, 5000) ||
        xax_wake_signal(&state, true, true, 5001))
        return 6;
    return 0;
}
