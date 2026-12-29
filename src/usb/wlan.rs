// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! One usbfs-mapped bulk IN buffer, reused for the lifetime of the adapter.
use super::{InputEndpoint, transfer_error};
use nix::{
    errno::Errno,
    libc::c_void,
    poll::{PollFd, PollFlags, poll},
    sys::mman::{MapFlags, ProtFlags, mmap, munmap},
};
use std::{
    cell::UnsafeCell,
    io,
    num::NonZeroUsize,
    os::fd::{AsRawFd, BorrowedFd},
    ptr::{self, NonNull},
    slice,
};

const CAPACITY: usize = InputEndpoint::Wlan.capacity();

// linux/usbdevice_fs.h: usbdevfs_urb with no trailing isochronous descriptors.
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: NonNull<c_void>,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    stream_id: u32,
    error_count: i32,
    signr: u32,
    usercontext: *mut c_void,
}

nix::ioctl_read!(submit, b'U', 10, Urb);
nix::ioctl_write_ptr_bad!(discard, nix::request_code_none!(b'U', 11), Urb);
nix::ioctl_read_bad!(
    reap,
    nix::request_code_write!(b'U', 13, size_of::<*mut Urb>()),
    *mut Urb
);

pub(super) struct Receiver {
    // usbfs identifies a submission by this address and writes its result
    // back on REAPURBNDELAY. It must remain stable even on teardown errors.
    urb: Box<UnsafeCell<Urb>>,
    pending: bool,
}

// The allocation and mapping have no thread affinity. Usb's mutex gives one
// reader exclusive access, and only that reader submits/reaps asynchronous I/O.
unsafe impl Send for Receiver {}

impl Receiver {
    pub(super) fn new(fd: BorrowedFd<'_>) -> io::Result<Self> {
        // A shared mapping on the same usbfs file as SUBMITURB lets Linux DMA
        // into this allocation directly. The transfer length excludes page padding.
        let buffer = unsafe {
            mmap(
                None,
                NonZeroUsize::new(CAPACITY).unwrap(),
                ProtFlags::PROT_READ | ProtFlags::PROT_WRITE,
                MapFlags::MAP_SHARED,
                fd,
                0,
            )
        }
        .inspect_err(|e| eprintln!("Cannot map {CAPACITY}-byte WLAN receive buffer: {e}"))?;
        Ok(Self {
            urb: Box::new(UnsafeCell::new(Urb {
                kind: 3, // USBDEVFS_URB_TYPE_BULK
                endpoint: InputEndpoint::Wlan as u8,
                status: 0,
                flags: 0,
                buffer,
                buffer_length: CAPACITY as i32,
                actual_length: 0,
                start_frame: 0,
                stream_id: 0,
                error_count: 0,
                signr: 0,
                usercontext: ptr::null_mut(),
            })),
            pending: false,
        })
    }

    pub(super) fn read(&mut self, fd: BorrowedFd<'_>, timeout_ms: u16) -> io::Result<Vec<u8>> {
        if self.pending {
            return Err(io::Error::other("previous WLAN USB request was not reaped"));
        }
        let raw_fd = fd.as_raw_fd();
        let request = self.urb.get();
        // The descriptor and its mapping stay live through completion (or
        // file close on a fatal error). No Rust slice aliases an active DMA.
        unsafe { submit(raw_fd, request) }.map_err(|e| transfer_error(fd, e))?;
        self.pending = true;

        let mut events = [PollFd::new(fd, PollFlags::POLLOUT)];
        let wait_error = match poll(&mut events, timeout_ms) {
            Ok(0) => Some(Errno::ETIMEDOUT),
            Ok(_) => None,
            Err(e) => Some(e),
        };
        if wait_error.is_some() {
            // DISCARDURB synchronously kills an outstanding URB. EINVAL means
            // completion won the race; reap and use the actual transfer status.
            match unsafe { discard(raw_fd, request) } {
                Ok(_) | Err(Errno::EINVAL) => {}
                Err(e) => return Err(transfer_error(fd, e)),
            }
        }
        let mut completed = ptr::null_mut();
        loop {
            match unsafe { reap(raw_fd, &mut completed) } {
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(transfer_error(fd, e)),
                Ok(_) => break,
            }
        }
        self.completed_packet(fd, completed, wait_error)
    }

    fn completed_packet(
        &mut self,
        fd: BorrowedFd<'_>,
        completed: *mut Urb,
        wait_error: Option<Errno>,
    ) -> io::Result<Vec<u8>> {
        if completed != self.urb.get() {
            return Err(io::Error::other(
                "unexpected USB request on WLAN completion",
            ));
        }
        self.pending = false;
        let urb = self.urb.get_mut();
        if urb.status != 0 {
            let errno = Errno::from_raw(-urb.status);
            if matches!(errno, Errno::ENOENT | Errno::ECONNRESET)
                && let Some(e) = wait_error
            {
                return Err(e.into());
            }
            return Err(transfer_error(fd, errno));
        }
        let len = urb.actual_length as usize;
        if len > CAPACITY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid WLAN USB completion length",
            ));
        }
        // Reaping transferred ownership back to userspace. Give the session
        // its own packet so the next submission can reuse the entire mapping.
        Ok(unsafe { slice::from_raw_parts(urb.buffer.as_ptr().cast::<u8>(), len) }.to_vec())
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // Usb closes its file before dropping this mapping. usbfs also holds
        // its own reference to mapped pages for the lifetime of every URB.
        unsafe {
            let _ = munmap(self.urb.get_mut().buffer, CAPACITY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::memfd::{MFdFlags, memfd_create};
    use std::{fs::File, os::fd::AsFd};

    #[test]
    fn mapped_completions_preserve_capacity_and_packet_ownership() -> io::Result<()> {
        let file = File::from(memfd_create(c"wlan-test", MFdFlags::MFD_CLOEXEC)?);
        file.set_len(CAPACITY as u64)?;
        let fd = file.as_fd();
        let mut rx = Receiver::new(fd)?;
        let request = rx.urb.get();
        let urb = rx.urb.get_mut();
        assert_eq!(urb.buffer_length, 33792);
        // This mapping has no device attached, so simulate two DMA completions.
        unsafe { ptr::write_bytes(urb.buffer.as_ptr(), 0xab, CAPACITY) };
        urb.actual_length = CAPACITY as i32;
        let full = rx.completed_packet(fd, request, None)?;
        let urb = rx.urb.get_mut();
        unsafe { urb.buffer.as_ptr().cast::<u8>().write(0xcd) };
        urb.actual_length = 1;
        // A successful completion can race the timeout and still carries data.
        assert_eq!(
            rx.completed_packet(fd, request, Some(Errno::ETIMEDOUT))?,
            [0xcd]
        );
        assert_eq!(full, vec![0xab; CAPACITY]);
        for length in [-1, CAPACITY as i32 + 1] {
            rx.urb.get_mut().actual_length = length;
            assert_eq!(
                rx.completed_packet(fd, request, None).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        for (status, expected) in [
            (Errno::ENOENT, Errno::ETIMEDOUT),
            (Errno::ENODEV, Errno::ENODEV),
        ] {
            rx.urb.get_mut().status = -(status as i32);
            let err = rx
                .completed_packet(fd, request, Some(Errno::ETIMEDOUT))
                .unwrap_err();
            assert_eq!(err.raw_os_error(), Some(expected as i32));
        }
        Ok(())
    }
}
