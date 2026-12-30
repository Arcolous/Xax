// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Nonblocking descriptors for controller traffic and optional TX status. The receive
//! filter runs before queuing, including when sharing a busy Wi-Fi channel.
use super::{
    Air, ControllerDelivery, PlaybackRate, feedback,
    hardware::{MonitorLayout, RadioPolicy},
    interface::{
        GIP_PROTOCOL, HIGHER_RATE, HIGHEST_RATE, Interfaces, LOWER_RATE, SETUP_RATE, STEREO_RATE,
    },
    timing::{ReceiveClock, Timing},
};
use crate::wire::Mac;
use nix::{
    errno::Errno,
    libc,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{self, AddressFamily, MsgFlags, SockFlag, SockType},
};
use std::{
    cell::{Cell, RefCell},
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    time::{Duration, Instant},
};

#[derive(Debug)]
struct InterfaceStopped;
impl std::fmt::Display for InterfaceStopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Xbox Wi-Fi interface stopped")
    }
}
impl std::error::Error for InterfaceStopped {}

// Only a monitor removed by its own deadline can treat a hangup as
// normal completion. A read, filter or file failure must stay visible.
pub(super) fn capture_ended(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<InterfaceStopped>())
        || matches!(error.raw_os_error(), Some(libc::ENETDOWN | libc::ENODEV))
}

// AF_PACKET checks the injected datagram against the monitor's MTU.
// An 8 ms stereo period at 48 kHz can request 1540 bytes of PCM alone,
// before the GIP, CCMP, QoS and radiotap headers.
const MONITOR_MTU: u32 = 2048;

pub(super) struct Socket {
    fd: OwnedFd,
    stereo: Cell<StereoRate>,
    tx: RefCell<Box<[u8; 4096]>>,
    status_due: Cell<bool>,
    timing: Option<Box<RefCell<Timing>>>,
    clock: RefCell<ReceiveClock>,
    pub interfaces: Interfaces,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum StereoRate {
    #[default]
    Idle,
    Active(PlaybackRate),
    // An optional rate was refused. Stay at 24 until playback stops.
    Limited,
    Refused,
}

impl StereoRate {
    fn playing(self) -> bool {
        matches!(self, Self::Active(_) | Self::Limited)
    }

    fn update(
        self,
        target: Option<PlaybackRate>,
        mut apply: impl FnMut(u8) -> io::Result<()>,
    ) -> Self {
        let (rate, next) = match (self, target) {
            (Self::Idle, None) => return self,
            (_, None) => (SETUP_RATE, Self::Idle),
            (Self::Idle, Some(_)) => (STEREO_RATE, Self::Active(PlaybackRate::Normal)),
            (Self::Active(current), Some(wanted)) if current != wanted => {
                let value = match wanted {
                    PlaybackRate::Normal => STEREO_RATE,
                    PlaybackRate::Lower => LOWER_RATE,
                    PlaybackRate::Higher => HIGHER_RATE,
                    PlaybackRate::Highest => HIGHEST_RATE,
                };
                (value, Self::Active(wanted))
            }
            _ => return self,
        };
        match apply(rate) {
            Ok(()) => next,
            Err(err) if matches!(rate, HIGHER_RATE | HIGHEST_RATE | LOWER_RATE) => {
                // Reassert the known rate even on an ambiguous netlink error.
                eprintln!(
                    "Could not set Xbox headset transmit rate to {} Mb/s: {err}",
                    rate / 2
                );
                match apply(STEREO_RATE) {
                    Ok(()) => Self::Limited,
                    Err(_) => Self::Refused,
                }
            }
            Err(err) => {
                // Leave input live. Never retry on every audio period.
                eprintln!("Could not change Xbox headset transmit rate: {err}");
                if target.is_some() {
                    Self::Refused
                } else {
                    Self::Idle
                }
            }
        }
    }

    fn destination(self, monitor: u32, playback: bool, frame: &[u8]) -> Option<libc::sockaddr_ll> {
        // mac80211 selects the AP basic rate for its control protocol.
        // Only the socket metadata changes. The original protected QoS
        // frame, including any coalesced rumble, stays byte-for-byte intact.
        (self.playing() && playback && frame.starts_with(&[0x88, 0x42]))
            .then(|| packet_address(monitor, GIP_PROTOCOL))
    }
}

fn packet_address(monitor: u32, protocol: u16) -> libc::sockaddr_ll {
    libc::sockaddr_ll {
        sll_family: libc::AF_PACKET as u16,
        sll_protocol: protocol.to_be(),
        sll_ifindex: monitor as i32,
        sll_hatype: 0,
        sll_pkttype: 0,
        sll_halen: 0,
        sll_addr: [0; 8],
    }
}

pub(super) enum Input {
    Monitor(usize),
    Status(feedback::Report),
}

// One datagram per turn keeps timers and commands live. Give the monitor
// first use of a contested turn, then pay the outstanding status read even
// if a continuous stream of controller packets keeps the monitor ready.
fn monitor_turn(status_due: &Cell<bool>, monitor: bool, status: bool) -> bool {
    let take_monitor = monitor && !(status && status_due.get());
    status_due.set(take_monitor && status);
    take_monitor
}

fn op(code: u32, k: u32, jf: u8) -> libc::sock_filter {
    libc::sock_filter {
        code: code as u16,
        jt: 0,
        jf,
        k,
    }
}

// Classic BPF halfword loads are big endian. Leave the full little-endian
// radiotap length in X for all subsequent 802.11 field loads.
pub(super) fn radiotap_filter() -> Vec<libc::sock_filter> {
    use libc::{
        BPF_ABS, BPF_ALU, BPF_B, BPF_JGE, BPF_JMP, BPF_K, BPF_LD, BPF_LSH, BPF_MISC, BPF_OR,
        BPF_RET, BPF_TAX, BPF_X,
    };
    vec![
        op(BPF_LD | BPF_B | BPF_ABS, 3, 0),
        op(BPF_ALU | BPF_LSH | BPF_K, 8, 0),
        op(BPF_MISC | BPF_TAX, 0, 0),
        op(BPF_LD | BPF_B | BPF_ABS, 2, 0),
        op(BPF_ALU | BPF_OR | BPF_X, 0, 0),
        libc::sock_filter {
            jt: 1,
            ..op(BPF_JMP | BPF_JGE | BPF_K, 8, 0)
        },
        op(BPF_RET | BPF_K, 0, 0),
        op(BPF_MISC | BPF_TAX, 0, 0),
    ]
}

fn receive_filter(fd: &OwnedFd, mac: Mac, layout: MonitorLayout) -> io::Result<()> {
    filtered_layout(fd, mac, layout, false, false)
}

fn filtered_layout(
    fd: &OwnedFd,
    mac: Mac,
    layout: MonitorLayout,
    observe_empty: bool,
    observe_playback: bool,
) -> io::Result<()> {
    use libc::{
        BPF_ABS, BPF_B, BPF_H, BPF_IND, BPF_JEQ, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W,
    };
    let padded_identify = match layout {
        MonitorLayout::Reference | MonitorLayout::SlimReceiver => false,
        MonitorLayout::Extended => true,
    };
    let observe_empty = observe_empty && layout != MonitorLayout::SlimReceiver;
    // Only accept traffic addressed to the Xbox AP, plus kernel TX status
    // for management, identification and requested reply timing from that AP.
    let first = u32::from_be_bytes(mac[..4].try_into().unwrap());
    let last = u16::from_be_bytes([mac[4], mac[5]]).into();
    let accept = op(BPF_RET | BPF_K, u32::MAX, 0);
    let reject = op(BPF_RET | BPF_K, 0, 0);
    let mut filter = radiotap_filter();
    filter.extend([
        // An out-of-bounds load rejects a truncated 802.11 header.
        op(BPF_LD | BPF_B | BPF_IND, 23, 0),
        op(BPF_LD | BPF_W | BPF_IND, 4, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, first, 3),
        op(BPF_LD | BPF_H | BPF_IND, 8, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, last, 1),
        accept,
        // Bit 15 indicates radiotap TX flags. Check the sender before
        // looking for management replies or a cleartext GIP Identify.
        op(BPF_LD | BPF_B | BPF_ABS, 5, 0),
        op(BPF_JMP | BPF_JSET | BPF_K, 0x80, 12),
        op(BPF_LD | BPF_W | BPF_IND, 10, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, first, 10),
        op(BPF_LD | BPF_H | BPF_IND, 14, 0),
        op(BPF_JMP | BPF_JEQ | BPF_K, last, 8),
        op(BPF_LD | BPF_B | BPF_IND, 0, 0),
        op(BPF_JMP | BPF_JSET | BPF_K, 0x0c, 5),
        // Optional null status follows the Identify checks. The reference
        // layout omits the eight instructions for padded Identify.
        op(
            BPF_JMP | BPF_JEQ | BPF_K,
            0x88,
            match (observe_empty, padded_identify) {
                (true, true) => 14,
                (true, false) => 6,
                _ => 5,
            },
        ),
        op(BPF_LD | BPF_B | BPF_IND, 1, 0),
        libc::sock_filter {
            // Skip the cleartext Identify checks. Large protected TX
            // copies have their own optional length check at the end.
            jt: if observe_playback {
                4 + u8::from(padded_identify) * 8 + u8::from(observe_empty) * 3
            } else {
                3
            },
            ..op(BPF_JMP | BPF_JSET | BPF_K, 0x40, 0)
        },
        op(BPF_LD | BPF_H | BPF_IND, 26, 0),
        op(
            BPF_JMP | BPF_JEQ | BPF_K,
            0x0420,
            if padded_identify { 2 } else { 1 },
        ),
        accept,
        reject,
    ]);
    if padded_identify {
        // A padded Identify TX copy must advertise FLAGS. The parser
        // verifies DATAPAD at its aligned offset and the exact MPDU size.
        filter.extend([
            op(BPF_LD | BPF_B | BPF_ABS, 4, 0),
            op(BPF_JMP | BPF_JSET | BPF_K, 2, 5),
            op(BPF_LD | BPF_H | BPF_IND, 24, 0),
            op(
                BPF_JMP | BPF_JEQ | BPF_K,
                u32::from(super::COMMAND_TID) << 8,
                3,
            ),
            op(BPF_LD | BPF_H | BPF_IND, 28, 0),
            op(BPF_JMP | BPF_JEQ | BPF_K, 0x0420, 1),
            accept,
            reject,
        ]);
    }
    if observe_empty {
        filter.extend([op(BPF_JMP | BPF_JEQ | BPF_K, 0xc8, 1), accept, reject]);
    }
    if observe_playback {
        filter.extend([
            op(BPF_LD | BPF_W | libc::BPF_LEN, 0, 0),
            op(BPF_JMP | libc::BPF_JGT | BPF_K, 1500, 1),
            accept,
            reject,
        ]);
    }
    attach_filter(fd, &mut filter)
}

pub(super) fn attach_filter(fd: &OwnedFd, filter: &mut [libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: Linux copies the program and all instructions within setsockopt.
    Errno::result(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ATTACH_FILTER,
            std::ptr::from_ref(&program).cast(),
            size_of_val(&program) as _,
        )
    })?;
    Ok(())
}

impl Socket {
    pub fn bind(interfaces: Interfaces, mac: Mac) -> io::Result<Self> {
        // Only the temporary transmit monitor needs this. A driver with a
        // fixed MTU can still carry input, controls and smaller audio formats.
        if let Err(e) = super::netlink::set_monitor_mtu(interfaces.monitor, MONITOR_MTU) {
            eprintln!("Could not set Xbox monitor MTU to {MONITOR_MTU} for headset audio: {e}");
        }
        let fd = Self::monitor_fd(interfaces.monitor, mac, interfaces.policy.monitor)?;
        // Only Xax's monitor socket bypasses software queueing, including
        // the pairing retry. The station's network qdisc stays unchanged.
        let enabled = 1i32;
        // SAFETY: setsockopt copies this integer before returning.
        Errno::result(unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_PACKET,
                libc::PACKET_QDISC_BYPASS,
                std::ptr::from_ref(&enabled).cast(),
                size_of_val(&enabled) as _,
            )
        })?;
        Ok(Self {
            clock: RefCell::new(ReceiveClock::start(&fd)),
            fd,
            stereo: Cell::default(),
            tx: RefCell::new(Box::new([0; 4096])),
            status_due: Cell::new(false),
            timing: None,
            interfaces,
        })
    }

    pub(super) fn monitor_fd(monitor: u32, mac: Mac, layout: MonitorLayout) -> io::Result<OwnedFd> {
        Self::filtered_fd(monitor, |fd| receive_filter(fd, mac, layout))
    }

    pub(super) fn filtered_fd(
        monitor: u32,
        filter: impl FnOnce(&OwnedFd) -> io::Result<()>,
    ) -> io::Result<OwnedFd> {
        // Protocol zero receives nothing until the filter and bind are in place.
        let fd = socket::socket(
            AddressFamily::Packet,
            SockType::Raw,
            SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            None,
        )?;
        filter(&fd)?;
        let addr = packet_address(monitor, libc::ETH_P_ALL as u16);
        // SAFETY: addr is an initialized sockaddr_ll with its exact ABI length.
        Errno::result(unsafe {
            libc::bind(
                fd.as_raw_fd(),
                std::ptr::from_ref(&addr).cast(),
                size_of_val(&addr) as _,
            )
        })?;
        Ok(fd)
    }

    pub fn read(&self, buf: &mut [u8], timeout: Duration) -> io::Result<Option<usize>> {
        Self::read_fd(&self.fd, buf, timeout)
    }

    pub(super) fn observe_empty(&self, mac: Mac) -> io::Result<()> {
        let policy = self.interfaces.policy;
        if policy.adapt.timing && policy.delivery == ControllerDelivery::HostManaged {
            filtered_layout(&self.fd, mac, policy.monitor, true, false)?;
        }
        Ok(())
    }

    // Optional local TX completion reports. A refusal leaves the original
    // filter in place and timing recovery can still use controller feedback.
    pub(super) fn observe_replies(&self, mac: Mac) -> io::Result<()> {
        let policy = self.interfaces.policy;
        if policy.wake_recovery {
            if policy.observe_stereo()
                && filtered_layout(&self.fd, mac, policy.monitor, true, true).is_ok()
            {
                return Ok(());
            }
            filtered_layout(&self.fd, mac, policy.monitor, true, false)?;
        }
        Ok(())
    }

    pub fn enable_timing(&mut self, mac: Mac) {
        self.timing = Some(Box::new(RefCell::new(Timing::new(mac))));
    }

    pub(super) fn diagnostic_timing(&self) -> serde_json::Value {
        self.timing
            .as_ref()
            .map(|s| {
                s.borrow_mut()
                    .snapshot(&self.fd, self.interfaces.feedback.is_some())
            })
            .unwrap_or_default()
    }

    pub fn report_timing(&mut self) {
        if let Some(timing) = self.timing.take() {
            timing
                .into_inner()
                .report(&self.fd, self.interfaces.feedback.is_some());
        }
    }

    pub fn max_queue_us(&self) -> Option<u64> {
        self.clock.borrow().max_queue_us
    }

    pub fn finish_input(&self) {
        if let Some(timing) = &self.timing {
            timing.borrow_mut().finish_input();
        }
    }

    // Report only time spent polling. Receiving and decoding a status or
    // monitor frame is input-loop work even when it yields no usable packet.
    pub fn read_input(
        &self,
        buf: &mut [u8],
        timeout: Duration,
        precise: bool,
    ) -> io::Result<(Duration, Option<Input>)> {
        let wait = |fds: &mut [PollFd<'_>]| -> io::Result<_> {
            let start = Instant::now();
            let ready = if precise {
                // The learned offsets differ by less than a millisecond.
                // Wait once, still interruptible by any inbound packet.
                let result = nix::poll::ppoll(fds, Some(timeout.into()), None);
                Self::poll_result(fds, result)?
            } else {
                Self::ready(fds, timeout)?
            };
            Ok((ready, start.elapsed()))
        };
        let monitor = PollFd::new(self.fd.as_fd(), PollFlags::POLLIN);
        let (ready, waited);
        if let Some(status) = &self.interfaces.feedback {
            let mut fds = [monitor, PollFd::new(status.fd.as_fd(), PollFlags::POLLIN)];
            (ready, waited) = wait(&mut fds)?;
            if !ready {
                return Ok((waited, None));
            }
            let readable =
                |fd: &PollFd<'_>| fd.revents().is_some_and(|p| p.contains(PollFlags::POLLIN));
            if !monitor_turn(&self.status_due, readable(&fds[0]), readable(&fds[1])) {
                let report = status.receive(buf);
                if let Some(timing) = &self.timing {
                    timing.borrow_mut().status(&report, Instant::now());
                }
                return Ok((waited, report.ok().flatten().map(Input::Status)));
            }
        } else {
            (ready, waited) = wait(&mut [monitor])?;
            if !ready {
                return Ok((waited, None));
            }
        }
        let mut timing = self.timing.as_ref().map(|t| t.borrow_mut());
        let result = self
            .clock
            .borrow_mut()
            .receive(&self.fd, buf, timing.as_deref_mut());
        Ok((
            waited,
            Self::received(result, buf.len())?.map(Input::Monitor),
        ))
    }

    pub(super) fn read_fd(
        fd: &OwnedFd,
        buf: &mut [u8],
        timeout: Duration,
    ) -> io::Result<Option<usize>> {
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        if !Self::ready(&mut fds, timeout)? {
            return Ok(None);
        }
        Self::received(
            socket::recv(fd.as_raw_fd(), buf, MsgFlags::MSG_TRUNC),
            buf.len(),
        )
    }

    // The optional capture runs on its own socket and thread. Read the
    // kernel timestamp so a scheduling delay doesn't shift a burst of
    // headers past the setup event that those frames triggered.
    pub(super) fn capture_fd(
        fd: &OwnedFd,
        buf: &mut [u8],
        timeout: Duration,
        clock: &mut ReceiveClock,
    ) -> io::Result<Option<usize>> {
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        if !Self::ready(&mut fds, timeout)? {
            return Ok(None);
        }
        clock.max_queue_us = None;
        Self::received(clock.receive(fd, buf, None), buf.len())
    }

    pub(super) fn set_stereo(&self, target: Option<PlaybackRate>) {
        self.stereo.set(
            self.stereo
                .get()
                .update(target, |rate| self.interfaces.stereo_rate(rate)),
        );
    }

    fn inject(&self, rt: &[u8], frame: &[u8], setup: bool, playback: bool) -> io::Result<()> {
        let target = self
            .stereo
            .get()
            .destination(self.interfaces.monitor, playback, frame);
        let result = send_monitor(&self.fd, &mut self.tx.borrow_mut(), rt, frame, target);
        if let Some(timing) = &self.timing {
            timing
                .borrow_mut()
                .monitor(frame, setup, &result, Instant::now());
        }
        result
    }

    fn ready(fds: &mut [PollFd<'_>], timeout: Duration) -> io::Result<bool> {
        let result = poll(
            fds,
            PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX),
        );
        Self::poll_result(fds, result)
    }

    fn poll_result(fds: &[PollFd<'_>], result: nix::Result<i32>) -> io::Result<bool> {
        match result {
            Ok(0) | Err(Errno::EINTR) => Ok(false),
            Err(e) => Err(e.into()),
            Ok(_)
                if fds[0].any().unwrap_or(true)
                    && !fds[0]
                        .revents()
                        .is_some_and(|p| p.contains(PollFlags::POLLIN)) =>
            {
                Err(io::Error::other(InterfaceStopped))
            }
            Ok(_) => Ok(true),
        }
    }

    fn received(result: nix::Result<usize>, capacity: usize) -> io::Result<Option<usize>> {
        match result {
            Ok(n) => Ok((n > 0 && n <= capacity).then_some(n)),
            Err(Errno::EAGAIN | Errno::EINTR) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }
}

// Preserve sequence and ordering throughout. For U-APSD mac80211 uses
// the rate fields to store the time a frame entered the power-save queue.
// Leave rate selection to the driver when the controller wakes.
fn radiotap(setup: bool, driver_rate: bool, frame_len: usize) -> &'static [u8] {
    match driver_rate {
        true => &[0, 0, 10, 0, 0, 0x80, 0, 0, 0x30, 0],
        false if setup => &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x30, 0],
        // Full 48 kHz stereo periods exceed 1500 bytes. At HT MCS 2
        // they still take under 1 ms and require fewer retries than
        // at the MCS 6 rate used for short controller commands.
        false if frame_len > 1500 => &[0, 0, 13, 0, 0, 0x80, 8, 0, 0x30, 0, 7, 0, 2],
        false => &[0, 0, 13, 0, 0, 0x80, 8, 0, 0x30, 0, 7, 0, 6],
    }
}

fn playback_radiotap(driver_rate: bool, len: usize, once: bool) -> &'static [u8] {
    if !once {
        radiotap(false, driver_rate, len)
    } else if !driver_rate && len > 1500 {
        &[0, 0, 13, 0, 0, 0x80, 8, 0, 0x38, 0, 7, 0, 2]
    } else {
        single_attempt_null(false, driver_rate)
    }
}

// One management retry at the advertised 6 Mb/s basic rate. Request
// ordering, but leave ACKs and the AP management sequence to mac80211.
const PAIR_RADIOTAP: &[u8] = &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x20, 0];

// Preserve the fixed setup and play rates. TX_NOACK prevents the card
// from retrying an empty reply after its controller wake has passed.
fn single_attempt_null(setup: bool, driver_rate: bool) -> &'static [u8] {
    if driver_rate {
        &[0, 0, 10, 0, 0, 0x80, 0, 0, 0x38, 0]
    } else if setup {
        &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x38, 0]
    } else {
        &[0, 0, 13, 0, 0, 0x80, 8, 0, 0x38, 0, 7, 0, 6]
    }
}

fn send_monitor(
    fd: &OwnedFd,
    packet: &mut [u8; 4096],
    rt: &[u8],
    frame: &[u8],
    target: Option<libc::sockaddr_ll>,
) -> io::Result<()> {
    let Some(data) = packet.get_mut(..rt.len().saturating_add(frame.len())) else {
        return Err(io::Error::other("oversized Xbox frame"));
    };
    data[..rt.len()].copy_from_slice(rt);
    data[rt.len()..].copy_from_slice(frame);
    let sent = if let Some(addr) = target {
        // SAFETY: the data slice and initialized sockaddr_ll remain valid
        // for the call. AF_PACKET/SOCK_RAW sends the supplied bytes verbatim.
        Errno::result(unsafe {
            libc::sendto(
                fd.as_raw_fd(),
                data.as_ptr().cast(),
                data.len(),
                0,
                std::ptr::from_ref(&addr).cast(),
                size_of_val(&addr) as _,
            )
        })? as usize
    } else {
        socket::send(fd.as_raw_fd(), data, MsgFlags::empty())?
    };
    if sent != data.len() {
        return Err(io::Error::other("short Xbox Wi-Fi write"));
    }
    Ok(())
}

impl Air for Socket {
    fn policy(&self) -> &RadioPolicy {
        &self.interfaces.policy
    }

    fn fast_playback(&self) -> bool {
        self.stereo.get().playing()
    }

    fn adjustable_rate(&self) -> Option<PlaybackRate> {
        match self.stereo.get() {
            StereoRate::Active(rate) => Some(rate),
            _ => None,
        }
    }

    fn rejected(&self, reason: super::Rejection) {
        if let Some(timing) = &self.timing {
            timing.borrow_mut().rejected(reason);
        }
    }

    fn beacon(&self, pairing: bool) -> io::Result<()> {
        if pairing {
            self.set_stereo(None);
        }
        self.interfaces.pairing(pairing)
    }

    fn tune(&self, channel: u8, pairing: bool, scan: &[u8]) -> io::Result<super::interface::Tuned> {
        let tuned = self.interfaces.tune(channel, pairing, scan)?;
        self.stereo.set(StereoRate::Idle);
        Ok(tuned)
    }

    fn reply_worker(&self) -> io::Result<super::reply_station::Worker> {
        self.interfaces.reply_worker()
    }

    fn station_installer(&self) -> io::Result<super::stations::Installer> {
        self.interfaces.station_installer()
    }

    fn station_with(
        &self,
        peer: Mac,
        aid: Option<u16>,
        delivery: ControllerDelivery,
    ) -> io::Result<()> {
        self.interfaces.station_with(peer, aid, delivery)
    }

    fn retry_pairing(&self, frame: &[u8]) -> io::Result<()> {
        self.inject(PAIR_RADIOTAP, frame, true, false)
    }

    fn management(&self, frame: &[u8]) -> io::Result<u64> {
        self.set_stereo(None);
        let result = self.interfaces.management(frame);
        if let Some(timing) = &self.timing {
            timing
                .borrow_mut()
                .management(frame, &result, Instant::now());
        }
        result
    }

    fn transmit_null_once(
        &self,
        frame: &[u8; 26],
        setup: bool,
        driver_rate: bool,
    ) -> io::Result<()> {
        self.inject(single_attempt_null(setup, driver_rate), frame, setup, false)
    }

    fn transmit_playback(&self, frame: &[u8], driver_rate: bool, once: bool) -> io::Result<()> {
        // Size alone cannot distinguish protected mono from control data.
        self.inject(
            playback_radiotap(driver_rate, frame.len(), once),
            frame,
            false,
            true,
        )
    }

    fn transmit(&self, frame: &[u8], setup: bool, driver_rate: bool) -> io::Result<()> {
        let result = self.inject(
            radiotap(setup, driver_rate, frame.len()),
            frame,
            setup,
            false,
        );
        if setup
            && frame.first() == Some(&0x88)
            && frame.get(26..28) == Some(&[4, crate::gip::SYSTEM])
            && result.is_ok()
        {
            super::step(super::Step::Identify);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{self, tests::AP};
    use std::os::unix::net::UnixDatagram;

    #[test]
    fn stereo_rate_changes_once_per_transition_including_refusals() {
        for refused in [true, false] {
            let mut changes = Vec::new();
            let mut rate = StereoRate::Idle;
            for active in [false, true, true, true, false, false] {
                rate = rate.update(active.then_some(PlaybackRate::Normal), |value| {
                    changes.push(value);
                    if refused && value == STEREO_RATE {
                        Err(io::ErrorKind::Unsupported.into())
                    } else {
                        Ok(())
                    }
                });
                assert_eq!(
                    rate == StereoRate::Active(PlaybackRate::Normal),
                    active && !refused
                );
            }
            assert_eq!(changes, [STEREO_RATE, SETUP_RATE]);
            assert_eq!(rate, StereoRate::Idle);
        }
    }

    #[test]
    fn optional_rates_restore_playback_without_retrying_a_refused_change() {
        use PlaybackRate::{Higher, Highest, Lower, Normal};
        for (target, value) in [(Lower, 36), (Higher, 72), (Highest, 108)] {
            for refuse in [true, false] {
                let mut changes = Vec::new();
                let mut rate = StereoRate::Idle;
                for wanted in [Normal, target, target, Normal, target] {
                    rate = rate.update(Some(wanted), |requested| {
                        changes.push(requested);
                        if refuse && requested == value {
                            Err(io::ErrorKind::Unsupported.into())
                        } else {
                            Ok(())
                        }
                    });
                    assert!(rate.playing());
                }
                if refuse {
                    assert_eq!(changes, [48, value, 48]);
                    assert_eq!(rate, StereoRate::Limited);
                } else {
                    assert_eq!(changes, [48, value, 48, value]);
                    assert_eq!(rate, StereoRate::Active(target));
                }
                assert_eq!(
                    rate.update(None, |requested| {
                        assert_eq!(requested, SETUP_RATE);
                        Ok(())
                    }),
                    StereoRate::Idle
                );
            }
        }
    }

    #[test]
    fn monitor_mtu_fits_the_largest_protected_headset_period() -> io::Result<()> {
        use super::super::{Peer, ccmp};
        use crate::gip::{SYSTEM, packet};

        let mut peer = Peer::new(AP, [2; 6], ControllerDelivery::HostManaged);
        peer.key = Some(ccmp::Key::new(&[1; 16], 1)?);
        // 384 stereo frames, a clock correction frame and a motor update.
        let mut audio = packet(0x60, SYSTEM | 1, 1, &[0; 385 * 4]);
        audio.extend(packet(9, 0, 1, &crate::gamepad::stop_rumble()));
        let frame = peer.encode(AP, true, &audio)?;
        let active = StereoRate::Active(PlaybackRate::Normal);
        let target = active.destination(29, true, &frame).unwrap();
        assert_eq!(target.sll_protocol, GIP_PROTOCOL.to_be());
        assert_eq!(target.sll_ifindex, 29);
        for bytes in [256, 384] {
            let mono = peer.encode(AP, true, &packet(0x60, SYSTEM | 1, 2, &vec![0; bytes]))?;
            assert!(active.destination(29, true, &mono).is_some());
            assert!(active.destination(29, false, &mono).is_none());
        }
        for mode in [StereoRate::Idle, StereoRate::Refused] {
            assert!(mode.destination(29, true, &frame).is_none());
        }
        assert!(active.destination(29, false, &frame).is_none());
        assert!(active.destination(29, false, &frame[..200]).is_none());
        assert!(
            active
                .destination(29, true, &peer.encode(AP, false, &audio)?)
                .is_none()
        );
        for driver_rate in [false, true] {
            let rt = radiotap(false, driver_rate, frame.len());
            let size = rt.len() + frame.len();
            assert!(size > 1500 && size <= MONITOR_MTU as usize);
            if driver_rate {
                assert_eq!(rt, radiotap(false, true, 26));
            } else {
                assert_eq!(rt[12], 2);
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_only_opts_in_to_large_playback_status() -> io::Result<()> {
        for layout in [MonitorLayout::Reference, MonitorLayout::Extended] {
            for enabled in [false, true] {
                let (tx, rx) = UnixDatagram::pair()?;
                rx.set_nonblocking(true)?;
                let fd = OwnedFd::from(rx);
                filtered_layout(&fd, AP, layout, true, enabled)?;
                let rx = UnixDatagram::from(fd);
                for (sender, flags, len) in [
                    (AP, 0x80, 1584),
                    (AP, 0x80, 64),
                    ([4; 6], 0x80, 1584),
                    (AP, 0, 1584),
                ] {
                    let mut data = vec![0, 0, 10, 0, 0, flags, 0, 0, 0, 0];
                    data.extend(wire::frame(0x4288, sender, [2; 6], &[6, 0]));
                    data.resize(10 + len, 0);
                    tx.send(&data)?;
                    let mut bytes = [0; 1700];
                    if enabled && sender == AP && flags != 0 && len == 1584 {
                        assert_eq!(rx.recv(&mut bytes)?, data.len());
                    } else {
                        assert_eq!(
                            rx.recv(&mut bytes).unwrap_err().kind(),
                            io::ErrorKind::WouldBlock
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_empty_status_is_opt_in_on_compatible_cards() -> io::Result<()> {
        for (layout, enabled, expected) in [
            (MonitorLayout::Reference, false, false),
            (MonitorLayout::Reference, true, true),
            (MonitorLayout::SlimReceiver, true, false),
            (MonitorLayout::Extended, false, false),
            (MonitorLayout::Extended, true, true),
        ] {
            let (tx, rx) = UnixDatagram::pair()?;
            rx.set_nonblocking(true)?;
            let fd = OwnedFd::from(rx);
            filtered_layout(&fd, AP, layout, enabled, false)?;
            let rx = UnixDatagram::from(fd);
            for (sender, flags, subtype) in [
                (AP, 0x80, 0xc8),
                ([4; 6], 0x80, 0xc8),
                (AP, 0, 0xc8),
                (AP, 0x80, 0x48),
            ] {
                let mut data = vec![0, 0, 10, 0, 0, flags, 0, 0, 0, 0];
                data.extend(wire::frame(0x0200 | subtype, sender, [2; 6], &[0, 0]));
                tx.send(&data)?;
                let mut bytes = [0; 128];
                if expected && sender == AP && flags != 0 && subtype == 0xc8 {
                    assert_eq!(rx.recv(&mut bytes)?, data.len());
                } else {
                    assert_eq!(
                        rx.recv(&mut bytes).unwrap_err().kind(),
                        io::ErrorKind::WouldBlock
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn poll_hangup_can_be_identified_without_matching_error_text() -> io::Result<()> {
        let (read, write) = nix::unistd::pipe()?;
        drop(write);
        let mut fds = [PollFd::new(read.as_fd(), PollFlags::POLLIN)];
        let err = Socket::ready(&mut fds, Duration::from_millis(100)).unwrap_err();
        assert!(capture_ended(&err));
        assert_eq!(err.to_string(), "Xbox Wi-Fi interface stopped");
        assert!(!capture_ended(&io::Error::other(
            "Xbox Wi-Fi interface stopped"
        )));
        Ok(())
    }

    #[test]
    fn contested_reads_start_with_monitor_and_bound_feedback_delay() {
        let due = Cell::new(false);
        for _ in 0..1024 {
            assert!(monitor_turn(&due, true, true));
            assert!(!monitor_turn(&due, true, true));
        }
        assert!(monitor_turn(&due, true, true));
        assert!(monitor_turn(&due, true, false));
        assert!(monitor_turn(&due, true, true));
        assert!(!monitor_turn(&due, false, true));
        assert!(!monitor_turn(&due, false, true));
        assert!(monitor_turn(&due, true, true));
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams"]
    fn linux_wifi_filter_monitor_writes_one_exact_datagram_per_submission() -> io::Result<()> {
        let (tx, rx) = UnixDatagram::pair()?;
        let tx = OwnedFd::from(tx);
        rx.set_nonblocking(true)?;
        let mut scratch = [0xff; 4096];
        let mut received = [0; 4097];
        let peer = [2; 6];
        let setup = wire::frame(0x0288, AP, peer, &[6, 0, 4, 0x20, 3, 0]);
        let play = wire::frame(0x4288, AP, peer, &[6; 55]);
        let null = wire::frame(0x02c8, AP, peer, &[0, 0]);
        let retry = wire::frame(0x70, AP, peer, &wire::PAIR_RESPONSE);
        let full = vec![0xab; 4096 - radiotap(false, false, 4096).len()];
        for (rt, frame) in [
            (radiotap(false, false, full.len()), &full),
            (radiotap(true, false, setup.len()), &setup),
            (radiotap(false, false, play.len()), &play),
            (radiotap(false, false, null.len()), &null),
            (PAIR_RADIOTAP, &retry),
        ] {
            send_monitor(&tx, &mut scratch, rt, frame, None)?;
            let n = rx.recv(&mut received)?;
            assert_eq!(&received[..n], [rt, frame].concat());
        }
        assert!(
            send_monitor(
                &tx,
                &mut scratch,
                radiotap(false, false, 4084),
                &[0; 4084],
                None
            )
            .is_err()
        );
        assert_eq!(
            rx.recv(&mut received).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        Ok(())
    }

    #[test]
    fn pairing_retry_uses_ap_address_and_cannot_acknowledge_itself() {
        use super::super::frames;
        let peer = [0x7e, 0x02, 3, 4, 5, 6];
        let frame = wire::frame(0x70, AP, peer, &wire::PAIR_RESPONSE);
        let mut bytes = [PAIR_RADIOTAP, &frame].concat();
        let packet = &mut bytes[..];
        assert_eq!(&packet[..12], &[0, 0, 12, 0, 4, 0x80, 0, 0, 12, 0, 0x20, 0]);
        assert_eq!(&packet[12..], frame);
        assert!(frames::parse(packet, AP, MonitorLayout::Reference).is_err());
        packet[10] = 8; // an explicit no-ACK request cannot confirm delivery
        assert!(frames::parse(packet, AP, MonitorLayout::Reference).is_err());
    }

    #[test]
    fn playback_rate_and_order_are_independent_of_the_retry_limit() {
        for driver in [false, true] {
            for len in [301, 429, 1599] {
                let mut expected = radiotap(false, driver, len).to_vec();
                assert_eq!(playback_radiotap(driver, len, false), expected);
                expected[8] |= 8;
                assert_eq!(playback_radiotap(driver, len, true), expected);
            }
        }
    }

    #[test]
    fn single_attempt_null_changes_only_the_noack_flag() {
        for (setup, flags) in [(true, 10), (false, 8)] {
            let mut expected = radiotap(setup, false, 26).to_vec();
            expected[flags] |= 0x08;
            assert_eq!(single_attempt_null(setup, false), expected);
            let mut driver = radiotap(setup, true, 26).to_vec();
            driver[8] |= 0x08;
            assert_eq!(single_attempt_null(setup, true), driver);
        }
    }

    #[test]
    fn setup_selects_the_basic_rate_only_until_input_is_ready() {
        for setup in [true, false] {
            assert_eq!(
                radiotap(setup, true, 26),
                [0, 0, 10, 0, 0, 0x80, 0, 0, 0x30, 0]
            );
        }
        let startup = radiotap(true, false, 32);
        assert_eq!(startup.len(), usize::from(startup[2]));
        assert_eq!(&startup[4..], &[4, 0x80, 0, 0, 12, 0, 0x30, 0]);
        let playing = radiotap(false, false, 56);
        assert_eq!(playing.len(), usize::from(playing[2]));
        assert_eq!(&playing[4..], &[0, 0x80, 8, 0, 0x30, 0, 7, 0, 6]);
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_padded_identify_is_generic_only() -> io::Result<()> {
        for layout in [
            MonitorLayout::Reference,
            MonitorLayout::SlimReceiver,
            MonitorLayout::Extended,
        ] {
            let (tx, rx) = UnixDatagram::pair()?;
            rx.set_nonblocking(true)?;
            let fd = OwnedFd::from(rx);
            receive_filter(&fd, AP, layout)?;
            let rx = UnixDatagram::from(fd);
            for len in [12u16, 512] {
                let mut data = vec![0; usize::from(len)];
                data[2..4].copy_from_slice(&len.to_le_bytes());
                data[4..6].copy_from_slice(&[2, 128]);
                data[8] = 0x20;
                data.extend(wire::frame(
                    0x0288,
                    AP,
                    [2; 6],
                    &[6, 0, 0, 0, 4, 0x20, 1, 0],
                ));
                let mut buf = [0; 1024];
                let offset = usize::from(len);
                for (index, mask) in [
                    (4, 2),
                    (offset + 1, 0x40),
                    (offset + 10, 1),
                    (offset + 24, 1),
                    (offset + 28, 1),
                    (offset + 29, 1),
                    (0, 0),
                ] {
                    data[index] ^= mask;
                    tx.send(&data)?;
                    let received = rx.recv(&mut buf);
                    if layout == MonitorLayout::Extended && mask == 0 {
                        let n = received?;
                        assert_eq!(buf[..n], data);
                        assert!(super::super::frames::parse(&mut buf[..n], AP, layout).is_ok());
                    } else {
                        assert_eq!(received.unwrap_err().kind(), io::ErrorKind::WouldBlock);
                    }
                    data[index] ^= mask;
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_delivers_padded_management_status_to_the_slim_decoder() -> io::Result<()> {
        use super::super::frames::{Kind, Reply, parse};
        let layout = MonitorLayout::SlimReceiver;
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd = OwnedFd::from(rx);
        receive_filter(&fd, AP, layout)?;
        let rx = UnixDatagram::from(fd);
        // RATE 6 Mb/s, TX_FLAGS FAIL, DATA_RETRIES, then the management
        // reply and four zeros. Both the filter and decoder must accept it.
        let mut data = vec![0, 0, 13, 0, 4, 0x80, 2, 0, 12, 0, 1, 0, 2];
        data.extend(wire::frame(0x70, AP, [2; 6], &wire::ENCRYPT_CONFIRM));
        data.extend([0; 4]);
        tx.send(&data)?;
        let mut bytes = [0; 128];
        let n = rx.recv(&mut bytes)?;
        assert!(matches!(
            parse(&mut bytes[..n], AP, layout).unwrap().kind,
            Kind::Sent(Reply::PaddedEncryptionFailure, false)
        ));
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_uses_both_radiotap_length_bytes() -> io::Result<()> {
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd = OwnedFd::from(rx);
        receive_filter(&fd, AP, MonitorLayout::Extended)?;
        let rx = UnixDatagram::from(fd);
        let check = |data: &[u8], expected: bool| -> io::Result<()> {
            tx.send(data)?;
            let mut bytes = [0; 4096];
            let read = rx.recv(&mut bytes);
            if expected {
                assert_eq!(&bytes[..read?], data);
            } else {
                assert_eq!(read.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            }
            Ok(())
        };
        for len in [7u16, 8, 255, 256, 268, 513, 1024] {
            let offset = usize::from(len);
            let mut data = vec![0; offset];
            data[2..4].copy_from_slice(&len.to_le_bytes());
            data.extend(wire::frame(0x70, [2; 6], AP, &[]));
            check(&data, len >= 8)?;
            check(&data[..offset + 23], false)?;
            data[offset + 4] ^= 1;
            if len >= 256 {
                // A matching address at the low-byte offset must not pass.
                let fake = usize::from(len as u8) + 4;
                data[fake..fake + 6].copy_from_slice(&AP);
            }
            check(&data, false)?;
            data[2..4].copy_from_slice(&u16::MAX.to_le_bytes());
            check(&data, false)?;
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Linux Unix datagrams and SO_ATTACH_FILTER"]
    fn linux_wifi_filter_keeps_only_controller_traffic_and_own_management_status() -> io::Result<()>
    {
        let (tx, rx) = UnixDatagram::pair()?;
        rx.set_nonblocking(true)?;
        let fd = OwnedFd::from(rx);
        receive_filter(&fd, AP, MonitorLayout::Extended)?;
        let rx = UnixDatagram::from(fd);
        let other = [2; 6];
        let reply = wire::frame(0x70, AP, other, &wire::PAIR_RESPONSE);
        send_monitor(
            &tx.try_clone()?.into(),
            &mut [0; 4096],
            PAIR_RADIOTAP,
            &reply,
            None,
        )?;
        let mut buffer = [0; 128];
        let n = rx.recv(&mut buffer)?;
        assert_eq!(&buffer[..n], [PAIR_RADIOTAP, &reply].concat());
        for (src, dst, kind, status, expected) in [
            (other, AP, 0x70, false, true),
            (other, AP, 0x4188, false, true),
            (other, other, 0x4188, false, false),
            (AP, other, 0x70, true, true),
            (other, other, 0x70, true, false),
            (AP, other, 0x70, false, false),
            (AP, other, 0x4288, true, false),
            (AP, other, 0x0288, true, true),
            (AP, other, 0x0288, false, false),
        ] {
            for len in [12u16, 512] {
                let mut data = vec![0; usize::from(len)];
                data[2..4].copy_from_slice(&len.to_le_bytes());
                if status {
                    data[5] = 0x80;
                }
                data.extend(wire::frame(kind, src, dst, &[0, 0, 4, 0x20, 1, 0]));
                tx.send(&data)?;
                let read = rx.recv(&mut [0; 1024]);
                if expected {
                    assert_eq!(read?, data.len());
                } else {
                    assert_eq!(read.unwrap_err().kind(), io::ErrorKind::WouldBlock);
                }
            }
        }
        Ok(())
    }
}
