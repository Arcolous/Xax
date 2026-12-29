# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

# Sourced by the installer and again by the privileged deployment script.
ID=
if [[ -r /etc/os-release ]]; then
    . /etc/os-release
elif [[ -r /usr/lib/os-release ]]; then
    . /usr/lib/os-release
fi

state=/var/lib/xax
if [[ $ID == steamos ]]; then
    binary=$state/xax
    firmware_dir=$state
    licenses=$state
    config=/etc
else
    binary=/usr/local/bin/xax
    firmware_dir=/usr/lib/firmware/xax
    licenses=/usr/local/share/licenses/xax
    config=/usr/local/lib
fi
