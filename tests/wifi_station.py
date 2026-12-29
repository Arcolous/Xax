# SPDX-License-Identifier: GPL-3.0-only
# SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

"""Build the GET_INTERFACE reply used by the two private sysfs test trees."""
from pathlib import Path
from struct import pack


def station(name, phy, index, role=2):
    path = Path("/sys/class/net") / name
    (path / "ifindex").write_text(str(index))
    (path / "phy80211/index").write_text(str(phy))
    attrs = bytearray()
    for kind, value in [(1, phy), (3, index), (4, name.encode() + b"\0"), (5, role)]:
        data = value if isinstance(value, bytes) else pack("I", value)
        attrs += pack("HH", len(data) + 4, kind) + data
        attrs += bytes(-len(data) % 4)
    (path / "get_interface").write_bytes(attrs)


if __name__ == "__main__":
    import sys
    station(sys.argv[1], *map(int, sys.argv[2:]))
