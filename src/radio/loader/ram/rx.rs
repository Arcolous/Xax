//! One receive session on an external adapter. The host never writes
//! radio registers after starting this image.
use super::*;
#[cfg(xax_wake_ram)]
use std::time::Instant;

const LINUX_ROUTE: u32 = 0x03ff0223;
// MT_FCE_L2_STUFF_WR_MPDU_LEN_EN is set after upload. mt76x2u clears
// it in usb_mac.c. The RAM listener does the same when it selects RX.
const UPLOAD_ROUTE: u32 = LINUX_ROUTE | (1 << 4);

// Built from firmware/wake by the documented NDS32 build. The lab
// exercises the new link and checks it against the shipped image.
#[cfg(not(xax_wake_ram))]
pub(in crate::radio) const CODE: &[u8] =
    include_bytes!("../../../../firmware/wake/mt76x2/ram.text");
#[cfg(not(xax_wake_ram))]
const CONSTANTS: &[u8] = include_bytes!("../../../../firmware/wake/mt76x2/ram.constants");
#[cfg(xax_wake_ram)]
pub(in crate::radio) const CODE: &[u8] = include_bytes!(env!("XAX_RX_CODE"));
#[cfg(xax_wake_ram)]
const CONSTANTS: &[u8] = include_bytes!(env!("XAX_RX_CONSTANTS"));
const _: () = {
    assert!(!CODE.is_empty() && CODE.len() <= 9216 && CODE.len().is_multiple_of(4));
    assert!(!CONSTANTS.is_empty() && CONSTANTS.len() <= 256 && CONSTANTS.len().is_multiple_of(4));
};

// Preserve the MAC and BSSID, TX power tables, pin and band selection, gain and
// automatic level controls, receive filter and baseband bandwidth.
const CONTROLS: [u16; 24] = [
    0x1008, 0x100c, 0x1010, 0x1014, 0x1314, 0x1318, 0x131c, 0x1320, 0x1324, 0x1328, 0x132c, 0x1390,
    0x1394, 0x13a0, 0x13a4, 0x13a8, 0x13ac, 0x13b0, 0x13b4, 0x13d4, 0x13d8, 0x13dc, 0x1400, 0x2004,
];

pub(in crate::radio) struct Plan<'a> {
    peers: &'a [[u8; 6]],
    controls: [u32; CONTROLS.len()],
    pub(in crate::radio) usb: Option<descriptors::Descriptors>,
    pub(in crate::radio) kind: handoff::ImageMode,
}

fn snapshot<const N: usize>(bus: Port<'_>, addresses: [u16; N]) -> io::Result<[u32; N]> {
    let mut values = [0; N];
    for (value, addr) in values.iter_mut().zip(addresses) {
        *value = Radio(addr).get(bus)?;
        if *value == u32::MAX {
            return Err(io::Error::other(format!("unreadable control {addr:04x}")));
        }
    }
    Ok(values)
}

fn check(bus: Port<'_>, address: u16, mask: u32, expected: u32) -> io::Result<()> {
    let value = Radio(address).get(bus)?;
    if value == u32::MAX || value & mask != expected {
        return Err(io::Error::other(format!(
            "unexpected radio setting {address:04x}={value:08x}, expected {expected:08x} under mask {mask:08x}"
        )));
    }
    Ok(())
}

impl<'a> Plan<'a> {
    pub(in crate::radio) fn capture(
        bus: Port<'_>,
        receiver: handoff::Receiver,
        before: &handoff::Beacon,
        peers: &'a [[u8; 6]],
        kind: handoff::ImageMode,
    ) -> io::Result<Self> {
        if before.mac_ctrl != 12 || !(1..=16).contains(&peers.len()) {
            return Err(io::Error::other(
                "expected a closed AP and saved controllers",
            ));
        }
        check(bus, 0, !0, receiver.revision())?;
        check(bus, 0x1004, !0, 0)?;
        check(bus, 0x404, 1 << 4, 1 << 4)?; // MT_PBF_CFG_RX0Q_EN
        check(bus, 0x800, !0, 5)?;
        check(bus, 0x804, !0, 0x00154f0f)?;
        check(bus, 0x808, !0, 0x200)?;
        check(bus, 0x80c, !0, LINUX_ROUTE)?;
        check(bus, 0x810, !0, 0)?;
        check(bus, 0x824, !0, 0x60401c18)?;
        check(bus, 0x9c4, !10, 0x40000045)?;
        check(bus, 0x9b4, !0, 2)?;
        check(bus, 0x9bc, !1, 0)?;
        let channel = before.slot[20 + 50];
        check(bus, 0x132c, 6, if channel <= 14 { 4 } else { 2 })?;
        Ok(Self {
            peers: match kind {
                #[cfg(xax_wake_ram)]
                handoff::ImageMode::Return => &[],
                _ => peers,
            },
            controls: snapshot(bus, CONTROLS)?,
            usb: None,
            kind,
        })
    }

    pub(super) fn verify(&self, bus: Port<'_>) -> io::Result<()> {
        // Sample the fixed packet-engine controls while the MAC is still
        // silent. They cannot be read over USB after the image starts.
        let engine = snapshot(bus, [0x800, 0x804, 0x80c, 0x824])?;
        let [cso, extra] = snapshot(bus, [0x808, 0x810])?;
        let dma = Radio(0x9c4).get(bus)?;
        let first = Radio(0x9ac).get(bus)?;
        let second = Radio(0x9bc).get(bus)?;
        wake_trace!(
            "After transfer PSE {:08x}, parameters {:08x}, CSO {cso:08x}, route {:08x}, 0810={extra:08x}, flow {:08x}, DMA {dma:08x}, queue producers {first} and {second}.",
            engine[0],
            engine[1],
            engine[2],
            engine[3]
        );
        check(bus, 0x404, 1 << 4, 1 << 4)?;
        for (addr, value) in CONTROLS.into_iter().zip(self.controls) {
            if addr < 0x1100 {
                if Radio(addr).get(bus)? != value {
                    return Err(io::Error::other(
                        "MAC address or BSSID changed across upload",
                    ));
                }
                continue;
            }
            check(bus, addr, !0, value)?;
        }
        // On 76320044 the loader writes 1, but PSE still reads 5, just
        // as it did on Linux. Require that exact state before starting.
        if engine != [5, 0xf6154f0f, UPLOAD_ROUTE, 0x60402c28] || cso != 0x200 || extra != 0x1fff {
            return Err(io::Error::other(
                "unexpected packet engine state after transfer",
            ));
        }
        wake_trace!(
            "Radio settings unchanged. {} saved address(es) supplied.",
            self.peers.len()
        );
        Ok(())
    }

    pub(super) fn append(&self, data: &mut Vec<u8>) {
        data.extend(CONSTANTS);
        data.resize(512, 0);
        data.extend((self.peers.len() as u32).to_le_bytes());
        data.extend(self.peers.as_flattened());
        data.resize(512 + 4 + 16 * 6, 0);
        if let Some(usb) = &self.usb {
            usb.append(data);
        }
    }
}

#[derive(Debug, PartialEq)]
struct Status {
    state: u8,
    fault: u8,
    packets: u16,
    frames: u16,
    beacons: u16,
    last_size: u16,
}

impl Status {
    fn decode(data: [u8; 16], tag: u16) -> io::Result<Self> {
        let word = |i| u16::from_le_bytes([data[i], data[i + 1]]);
        let status = Self {
            state: data[4],
            fault: data[5],
            packets: word(8),
            frames: word(10),
            beacons: word(12),
            last_size: word(14),
        };
        if &data[..4] != b"XAX\x03"
            || word(6) != tag
            || !(1..=5).contains(&status.state)
            || (status.state == 5) != (status.fault != 0)
            || status.frames > status.packets
            || (status.state == 2
                && (status.frames == 0 || !(60..=4096).contains(&status.last_size)))
        {
            return Err(io::Error::other("invalid or stale receive report"));
        }
        Ok(status)
    }

    fn read(bus: Port<'_>, tag: u16) -> io::Result<Self> {
        let mut bytes = [0; 16];
        bus.0.control(0xc0, 0x59, tag, 0x4158, &mut bytes)?;
        Self::decode(bytes, tag)
    }

    fn result(&self) -> io::Result<()> {
        wake_trace!(
            "Receiver counted {} beacons, {} descriptors, {} frames, last length {}.",
            self.beacons,
            self.packets,
            self.frames,
            self.last_size
        );
        let message = match self.state {
            2 => {
                wake_trace!("Matched a saved controller association on the dongle. MAC stopped.");
                return Ok(());
            }
            3 => "no saved association within 15 seconds, MAC stopped",
            4 => "receive check canceled",
            5 => match self.fault {
                1 => "invalid saved address list or beacon",
                2 => "radio state changed",
                3 => "unexpected packet route or DMA controls",
                4 => "packet DMA did not stop",
                5 => "invalid receive queue",
                6 => "unexpected buffer address",
                7 => "invalid packet length",
                8 => "USB heartbeat lost",
                9 => "radio clock stopped",
                10 => "MAC shutdown unconfirmed, unplug immediately",
                11 => "no hardware beacons after 500 ms",
                _ => "unknown receiver fault",
            },
            _ => "MAC shutdown unconfirmed, unplug immediately",
        };
        Err(io::Error::other(message))
    }
}

fn timeout_report(bus: Port<'_>, version: u8, tag: u16) -> io::Result<[u8; 8]> {
    let mut data = [0; 16];
    bus.0.control(0xc0, 0x59, tag, 0x4158, &mut data)?;
    if &data[..3] != b"XAX" || data[3..6] != [version, 3, 0] || data[6..8] != tag.to_le_bytes() {
        return Err(io::Error::other("invalid receive summary"));
    }
    Ok(data[8..].try_into().unwrap())
}

#[cfg(xax_wake_ram)]
pub(in crate::radio) fn listen(bus: Port<'_>, stop: &AtomicBool) -> io::Result<()> {
    let canceled = || -> io::Result<bool> {
        Ok(stop.load(Ordering::Relaxed) || Path::new(power::SLEEP).try_exists()?)
    };
    if canceled()? {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let start = Instant::now();
    let result = (|| {
        let mut status = Status::read(bus, 1)?;
        if status.state == 1 {
            wake_trace!(
                "Listening for 15 seconds. Turn on one saved controller normally now. This test detects the request without connecting."
            );
        }
        let mut tag = 1;
        while status.state == 1 {
            sleep(Duration::from_millis(100));
            if canceled()? || start.elapsed() >= Duration::from_secs(16) {
                return Err(io::Error::other("host stopped the receive test"));
            }
            tag += 1;
            status = Status::read(bus, tag)?;
        }
        Ok(status)
    })();
    confirm(bus, result)?.result()?;
    wake_trace!("Awake detection only. No USB wake sent.");
    Ok(())
}

pub(super) fn after_resume(bus: Port<'_>, manual: bool) -> io::Result<bool> {
    let result = confirm(bus, Status::read(bus, 2))?;
    if manual && result.state == 4 {
        return Ok(false);
    }
    result.result()?;
    Ok(true)
}

fn confirm(bus: Port<'_>, result: io::Result<Status>) -> io::Result<Status> {
    // Always request shutdown, including a lost start reply. A terminal
    // result is latched and must survive this independently tagged read.
    let confirmation = Status::read(bus, u16::MAX)
        .map_err(|e| io::Error::other(format!("unplug immediately, no stop confirmation ({e})")))?;
    if confirmation != result? {
        return Err(io::Error::other("receiver stop confirmation changed"));
    }
    if confirmation.state == 3 {
        let [
            management,
            control,
            data,
            errors,
            probes,
            assoc,
            saved,
            addressed,
        ] = timeout_report(bus, 4, 0xfffe)?;
        wake_trace!(
            "Frames by type (counts capped at 255): {management} management, {control} control, {data} data, {errors} damaged or fragmented. {probes} probes, {assoc} associations, {saved} from saved senders, {addressed} to this receiver."
        );
        let stats = timeout_report(bus, 5, 0xfffd)?;
        let word = |i| u16::from_le_bytes([stats[i], stats[i + 1]]);
        wake_trace!(
            "MAC receive counters showed {} CRC errors, {} PHY errors, {} duplicates and {} overflows.",
            word(0),
            word(2),
            word(4),
            word(6)
        );
    }
    Ok(confirmation)
}

#[test]
fn receive_proof_needs_a_fresh_tag_and_a_complete_frame() {
    let good = *b"XAX\x03\x02\0\x34\x12\x09\0\x07\0\x12\0\x46\0";
    let decode = |bytes| Status::decode(bytes, 0x1234);
    decode(good).unwrap().result().unwrap();
    for (pos, bad) in [
        (3, 2),
        (4, 0),
        (4, 5),
        (5, 1),
        (6, 0),
        (8, 6),
        (10, 0),
        (14, 59),
        (15, 17),
    ] {
        let mut bytes = good;
        bytes[pos] = bad;
        assert!(decode(bytes).is_err());
    }
    for state in [1, 3, 4, 5] {
        let mut bytes = good;
        bytes[4] = state;
        bytes[5] = u8::from(state == 5);
        assert!(decode(bytes).unwrap().result().is_err());
    }
}
