// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Discover physical Xbox receivers independently of the active transport.
mod integrated;
mod receiver;
#[cfg(test)]
pub use receiver::Replug;
pub use receiver::{ReceiverControls, needs_replug};
mod wlan;
use nix::{
    errno::Errno,
    libc::c_void,
    poll::{PollFd, PollFlags, poll},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::fd::{AsFd, AsRawFd, BorrowedFd},
    path::{Path, PathBuf},
    sync::Mutex,
};

// The controller and its bond store both use the Xbox BSSID, not the
// desktop's (possibly randomized) station address.
pub fn xbox_address([a, b, c, d, e, f]: crate::wire::Mac) -> crate::wire::Mac {
    if a == 0x62 {
        [a, b, c, d, e, f]
    } else {
        [0x62, 0x45, 0xbd, d, e, f]
    }
}

#[derive(Clone, Copy)]
#[repr(u8)]
pub enum InputEndpoint {
    Wlan = 0x84,
    Command = 0x85,
}
const COMMAND_BYTES: usize = 0x0654;
impl InputEndpoint {
    pub const fn capacity(self) -> usize {
        match self {
            Self::Wlan => 0x8400,
            Self::Command => COMMAND_BYTES,
        }
    }
}

#[derive(Debug)]
pub struct Adapter {
    pub port: String,
    pub pid: String,
    pub node: PathBuf,
    pub driver: Option<String>,
}
impl Adapter {
    pub fn name(&self) -> &'static str {
        match self.pid.as_str() {
            "02e6" => "Xbox Wireless Adapter (original)",
            "02fe" => "Xbox Wireless Adapter (slim)",
            "02f9" | "091e" => "Integrated Xbox Wireless Receiver",
            _ => "Xbox Wireless Adapter",
        }
    }

    fn open_verified(&self) -> io::Result<File> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.node)
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("open {} for USB transfers: {e}", self.node.display()),
                )
            })?;
        let mut desc = [0; 18];
        file.read_exact(&mut desc)?;
        if desc[..2] != [18, 1]
            || desc[8..10] != 0x045eu16.to_le_bytes()
            || format!("{:04x}", u16::from_le_bytes([desc[10], desc[11]])) != self.pid
        {
            return Err(io::Error::other("USB descriptor changed during discovery"));
        }
        Ok(file)
    }

    pub fn sysfs(&self) -> PathBuf {
        Path::new("/sys/bus/usb/devices").join(&self.port)
    }
}
pub fn adapters() -> io::Result<Vec<Adapter>> {
    let mut out = Vec::new();
    for entry in fs::read_dir("/sys/bus/usb/devices")? {
        let path = entry?.path();
        match adapter_at(&path) {
            Ok(Some(adapter)) => out.push(adapter),
            Ok(None) => {}
            // Interfaces have no idVendor. Devices can also vanish mid-scan.
            Err(e) if e.kind() == io::ErrorKind::NotFound || disconnected(&e) => {}
            Err(e) => return Err(e),
        }
    }
    out.sort_by(|a, b| a.port.cmp(&b.port));
    Ok(out)
}

pub fn adapter_at(path: &Path) -> io::Result<Option<Adapter>> {
    let read = |key: &str| fs::read_to_string(path.join(key)).map(|s| s.trim().to_owned());
    if read("idVendor")? != "045e" {
        return Ok(None);
    }
    let pid = read("idProduct")?;
    if !matches!(pid.as_str(), "02e6" | "02fe" | "02f9" | "091e") {
        return Ok(None);
    }
    let port = path.file_name().unwrap().to_string_lossy().into_owned();
    let num = |key| -> io::Result<u16> { read(key)?.parse().map_err(io::Error::other) };
    let node = format!("/dev/bus/usb/{:03}/{:03}", num("busnum")?, num("devnum")?).into();
    let driver = match fs::read_link(path.join(format!("{port}:1.0/driver"))) {
        Ok(link) => link
            .file_name()
            .map(|name| name.to_string_lossy().into_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    Ok(Some(Adapter {
        port,
        pid,
        node,
        driver,
    }))
}

pub fn disconnected(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(nix::libc::ENODEV | nix::libc::ESHUTDOWN)
    )
}

// A disappearing hub can return EPROTO just before usbfs posts POLLHUP.
// Preserve real protocol errors on a device that remains connected.
fn transfer_error(fd: BorrowedFd<'_>, errno: Errno) -> io::Error {
    if errno == Errno::EPROTO {
        let mut events = [PollFd::new(fd, PollFlags::empty())];
        if poll(&mut events, 1000u16).is_ok()
            && events[0]
                .revents()
                .is_some_and(|flags| flags.contains(PollFlags::POLLHUP))
        {
            return Errno::ENODEV.into();
        }
    }
    errno.into()
}

fn driver_to_detach(name: Option<&str>, takeover: bool) -> io::Result<Option<&str>> {
    match name {
        None => Ok(None),
        Some("usbfs") => Err(io::Error::other(
            "another userspace process owns the adapter",
        )),
        Some(driver) if !takeover => Err(io::Error::other(format!(
            "{driver} owns the adapter (use --takeover to detach it)"
        ))),
        Some(driver) if driver.is_empty() || driver.len() >= 256 => {
            Err(io::Error::other("invalid USB driver name"))
        }
        Some(driver) => Ok(Some(driver)),
    }
}

#[repr(C)]
struct Control {
    kind: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut c_void,
}
#[repr(C)]
struct Bulk {
    endpoint: u32,
    length: u32,
    timeout: u32,
    data: *mut c_void,
}
#[repr(C)]
struct DisconnectClaim {
    interface: u32,
    flags: u32,
    driver: [u8; 256],
}
#[repr(C)]
struct InterfaceIoctl {
    interface: i32,
    code: i32,
    data: *mut c_void,
}
nix::ioctl_readwrite!(control_transfer, b'U', 0, Control);
nix::ioctl_readwrite!(bulk_transfer, b'U', 2, Bulk);
nix::ioctl_read!(claim, b'U', 15, u32);
nix::ioctl_read!(release, b'U', 16, u32);
nix::ioctl_readwrite!(interface_ioctl, b'U', 18, InterfaceIoctl);
nix::ioctl_none!(reset_device, b'U', 20);
nix::ioctl_read!(disconnect_claim, b'U', 27, DisconnectClaim);

fn control(
    file: BorrowedFd<'_>,
    kind: u8,
    request: u8,
    value: u16,
    index: u16,
    data: &mut [u8],
) -> io::Result<()> {
    let length = u16::try_from(data.len()).map_err(io::Error::other)?;
    let mut req = Control {
        kind,
        request,
        value,
        index,
        length,
        timeout: 1000,
        data: data.as_mut_ptr().cast(),
    };
    // The synchronous kernel copy stays within the borrowed buffer.
    let transferred = unsafe { control_transfer(file.as_raw_fd(), &mut req) };
    let n = transferred.map_err(|e| transfer_error(file, e))?;
    if n != i32::from(length) {
        return Err(io::Error::other("short USB control transfer"));
    }
    Ok(())
}

// One claim can span a recovery reset. Only failed transfers, resets and
// status requests touch the lock. Successful packet traffic never takes it.
#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct Stats {
    pub wlan_read_errors: u64,
    pub command_read_errors: u64,
    pub write_errors: u64,
    pub control_errors: u64,
    pub resets: u64,
}

#[derive(Default)]
struct Counters(Mutex<Stats>);

impl Counters {
    fn read_error(&self, ep: InputEndpoint, error: &io::Error) {
        if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
        ) {
            return;
        }
        let mut stats = self.0.lock().unwrap();
        match ep {
            InputEndpoint::Wlan => stats.wlan_read_errors += 1,
            InputEndpoint::Command => stats.command_read_errors += 1,
        }
    }
}

pub struct Usb {
    counters: Counters,
    file: File,
    wlan: Mutex<wlan::Receiver>,
    restore: bool,
}
impl Usb {
    // Request reprobe on the same usbfs descriptor after verifying the
    // receiver is safe to return to Linux.
    pub(crate) fn rebind(mut self) {
        self.restore = true;
    }

    #[cfg(all(test, xax_wake_ram))]
    pub fn allow_suspend(&self, allow: bool) -> io::Result<()> {
        nix::ioctl_none!(forbid_suspend, b'U', 33);
        nix::ioctl_none!(allow_suspend, b'U', 34);
        let request = if allow { allow_suspend } else { forbid_suspend };
        // SAFETY: Both usbfs ioctls take only this live device descriptor.
        unsafe { request(self.file.as_raw_fd())? };
        Ok(())
    }

    pub fn open(a: &Adapter, takeover: bool) -> io::Result<Self> {
        let displaced = driver_to_detach(a.driver.as_deref(), takeover)?;
        let file = a.open_verified()?;
        // Allocate before displacing a bound driver. A mapping failure leaves
        // the interface exactly as we found it.
        let wlan = wlan::Receiver::new(file.as_fd())?;
        let fd = file.as_raw_fd();
        // The kernel checks the bound driver and claims interface 0 atomically.
        // These repr(C) arguments are alive until their synchronous ioctl returns.
        unsafe {
            if let Some(driver) = displaced {
                let mut req = DisconnectClaim {
                    interface: 0,
                    flags: 1,
                    driver: [0; 256],
                };
                req.driver[..driver.len()].copy_from_slice(driver.as_bytes());
                disconnect_claim(fd, &mut req)?;
            } else {
                claim(fd, &mut 0)?;
            }
        }
        Ok(Self {
            file,
            counters: Counters::default(),
            wlan: Mutex::new(wlan),
            // The direct session replaces the mt76x2u firmware. Rebinding
            // it on this warm chip can hang driver probe until unplug.
            // Other displaced Xbox drivers can reuse the resident image.
            restore: displaced.is_some_and(|name| name != "mt76x2u"),
        })
    }
}
/// Synchronous USB transfers shared by the radio and the two receive endpoints.
pub trait Transfers: Sync {
    fn stats(&self) -> Stats;
    fn reset(&self) -> io::Result<()>;
    fn receive(&self, ep: InputEndpoint, timeout_ms: u16) -> io::Result<Vec<u8>>;
    fn control(
        &self,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> io::Result<()>;
    fn bulk(&self, ep: u8, data: &mut [u8], timeout: u32) -> io::Result<usize>;
}
impl Transfers for Usb {
    fn stats(&self) -> Stats {
        *self.counters.0.lock().unwrap()
    }

    fn receive(&self, ep: InputEndpoint, timeout_ms: u16) -> io::Result<Vec<u8>> {
        match ep {
            InputEndpoint::Wlan => self
                .wlan
                .lock()
                .unwrap()
                .read(self.file.as_fd(), timeout_ms),
            InputEndpoint::Command => {
                let mut bytes = [0; COMMAND_BYTES];
                self.bulk(ep as u8, &mut bytes, timeout_ms.into())
                    .map(|n| bytes[..n].to_vec())
            }
        }
        .inspect_err(|error| self.counters.read_error(ep, error))
    }

    fn reset(&self) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        // USBDEVFS_RESET is synchronous. Reassert our interface claim before
        // sending vendor requests, since Linux can unbind usbfs during reset.
        unsafe {
            reset_device(fd)?;
            claim(fd, &mut 0)?;
        }
        self.counters.0.lock().unwrap().resets += 1;
        Ok(())
    }

    fn control(
        &self,
        kind: u8,
        request: u8,
        value: u16,
        index: u16,
        data: &mut [u8],
    ) -> io::Result<()> {
        control(self.file.as_fd(), kind, request, value, index, data).inspect_err(|e| {
            self.counters.0.lock().unwrap().control_errors += 1;
            if !disconnected(e) {
                eprintln!("USB control {kind:#04x}/{request:#04x} value={value:#06x} index={index:#06x}: {e}");
            }
        })
    }
    fn bulk(&self, ep: u8, data: &mut [u8], timeout: u32) -> io::Result<usize> {
        let mut req = Bulk {
            endpoint: ep.into(),
            length: data.len().try_into().map_err(io::Error::other)?,
            timeout,
            data: data.as_mut_ptr().cast(),
        };
        // A separate borrowed buffer backs each synchronous endpoint request.
        let result = unsafe { bulk_transfer(self.file.as_raw_fd(), &mut req) }
            .map(|n| n as usize)
            .map_err(|e| transfer_error(self.file.as_fd(), e));
        if ep & 0x80 == 0 && !matches!(result, Ok(n) if n == data.len()) {
            self.counters.0.lock().unwrap().write_errors += 1;
        }
        result
    }
}
impl Drop for Usb {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        // fd remains open until both interface operations finish.
        unsafe {
            if let Err(e) = release(fd, &mut 0) {
                if matches!(e, nix::errno::Errno::ENODEV | nix::errno::Errno::ESHUTDOWN) {
                    return;
                }
                eprintln!("Release interface 0: {e}");
            }
            if self.restore {
                let mut req = InterfaceIoctl {
                    interface: 0,
                    code: nix::request_code_none!(b'U', 23) as i32,
                    data: std::ptr::null_mut(),
                };
                if let Err(e) = interface_ioctl(fd, &mut req)
                    && !matches!(e, nix::errno::Errno::ENODEV | nix::errno::Errno::ESHUTDOWN)
                {
                    eprintln!("Kernel driver reattach: {e}. Replug the adapter to reprobe.");
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    pub(crate) fn usb_packets(mut capture: &[u8]) -> Vec<&[u8]> {
        let mut packets = Vec::new();
        while !capture.is_empty() {
            let kind = u32::from_le_bytes(capture[..4].try_into().unwrap());
            let length = u32::from_le_bytes(capture[4..8].try_into().unwrap()) as usize;
            let (block, rest) = capture.split_at(length);
            capture = rest;
            if kind == 6 {
                // Enhanced Packet Block with a USBPcap pseudo-header.
                let captured = u32::from_le_bytes(block[20..24].try_into().unwrap()) as usize;
                let packet = &block[28..28 + captured];
                let usb_header = u16::from_le_bytes(packet[..2].try_into().unwrap());
                packets.push(&packet[usize::from(usb_header)..]);
            }
        }
        packets
    }

    pub(crate) fn slim_capture() -> io::Result<Vec<u8>> {
        const ELITE_SERIES_2: [u8; 32] = [
            0xb8, 0x6b, 0x02, 0x1b, 0x9f, 0x21, 0x4b, 0xe3, 0xbd, 0x32, 0xb9, 0x33, 0x06, 0x99,
            0x5e, 0x6a, 0x37, 0xaa, 0x05, 0x72, 0x6d, 0x32, 0xde, 0x68, 0x59, 0x14, 0x0a, 0x08,
            0x29, 0x03, 0xe9, 0xa7,
        ];
        let file =
            std::env::var_os("XAX_TEST_GIP_V2_CAPTURE").expect("set XAX_TEST_GIP_V2_CAPTURE");
        let raw = fs::read(file)?;
        assert_eq!(
            openssl::sha::sha256(&raw),
            ELITE_SERIES_2,
            "expected the Elite Series 2 Windows capture (firmware 4.8.1908.0)"
        );
        Ok(raw)
    }

    #[test]
    fn receive_counters_ignore_idle_polls_and_interrupts() {
        let counters = Counters::default();
        for ep in [InputEndpoint::Wlan, InputEndpoint::Command] {
            for errno in [nix::libc::ETIMEDOUT, nix::libc::EINTR, nix::libc::ENOMEM] {
                counters.read_error(ep, &io::Error::from_raw_os_error(errno));
            }
        }
        counters.read_error(
            InputEndpoint::Command,
            &io::Error::from_raw_os_error(nix::libc::EPIPE),
        );
        let stats = counters.0.into_inner().unwrap();
        assert_eq!(stats.wlan_read_errors, 1);
        assert_eq!(stats.command_read_errors, 2);
        assert_eq!(stats.write_errors, 0);
    }

    #[test]
    fn protocol_error_only_means_disconnect_after_hangup() {
        let (fd, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(
            transfer_error(fd.as_fd(), Errno::EPROTO).raw_os_error(),
            Some(nix::libc::EPROTO)
        );
        drop(peer);
        assert!(disconnected(&transfer_error(fd.as_fd(), Errno::EPROTO)));
        assert_eq!(
            transfer_error(fd.as_fd(), Errno::EPIPE).raw_os_error(),
            Some(nix::libc::EPIPE)
        );
    }

    #[test]
    fn takeover_rejects_a_wifi_device_reusing_the_usb_node() -> io::Result<()> {
        use nix::sys::memfd::{MFdFlags, memfd_create};
        use std::io::Write;

        let mut node = File::from(memfd_create(c"usb-node", MFdFlags::empty())?);
        let mut descriptor = [0; 18];
        descriptor[..2].copy_from_slice(&[18, 1]);
        descriptor[8..12].copy_from_slice(&[0x8d, 0x0e, 0x12, 0x76]);
        node.write_all(&descriptor)?;
        let stale = Adapter {
            port: "2-1".into(),
            pid: "02e6".into(),
            node: format!("/proc/self/fd/{}", node.as_raw_fd()).into(),
            driver: Some("mt76x2u".into()),
        };
        let error = Usb::open(&stale, true)
            .err()
            .expect("must reject the replacement");
        assert_eq!(error.to_string(), "USB descriptor changed during discovery");
        Ok(())
    }

    #[test]
    fn takeover_matches_the_current_kernel_owner() {
        for takeover in [false, true] {
            assert_eq!(driver_to_detach(None, takeover).unwrap(), None);
            assert!(driver_to_detach(Some("usbfs"), takeover).is_err());
        }
        for owner in ["mt76x2u", "another-dongle-driver"] {
            assert!(driver_to_detach(Some(owner), false).is_err());
            assert_eq!(driver_to_detach(Some(owner), true).unwrap(), Some(owner));
        }
        assert!(driver_to_detach(Some(&"a".repeat(256)), true).is_err());
    }
}
