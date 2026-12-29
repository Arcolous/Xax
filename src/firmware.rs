// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Direct USB is opt-in. Verify a supplied local file before opening any
//! device and keep the verified bytes through reconnects and suspend.
use crate::{radio, trust};
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub struct Image {
    pid: &'static str,
    bytes: Vec<u8>,
}

pub fn product(digest: &str) -> Option<&'static str> {
    include_str!("../packaging/usb.sha256")
        .lines()
        .find_map(|line| {
            let (hash, file) = line.split_once("  ")?;
            (hash == digest).then_some(file)?.strip_suffix(".bin")
        })
}

impl Image {
    pub fn read(file: &Path) -> io::Result<Self> {
        let error = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", file.display()));
        const MAX_BYTES: u64 = 128 * 1024;
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(file)
            .map_err(error)?;
        let metadata = input.metadata().map_err(error)?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return Err(io::Error::other(
                "expected a local Xbox adapter firmware file",
            ));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        input
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(error)?;
        let pid = product(&trust::fingerprint(&bytes)).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "unrecognized USB firmware checksum",
            )
        })?;
        radio::firmware_parts(&bytes)?;
        Ok(Self { pid, bytes })
    }

    pub fn for_adapter(&self, pid: &str) -> io::Result<&[u8]> {
        if self.pid != pid {
            return Err(io::Error::other(format!(
                "local firmware is for 045e:{}, adapter is 045e:{pid}",
                self.pid
            )));
        }
        Ok(&self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_digest_and_model_are_accepted() {
        for line in include_str!("../packaging/usb.sha256").lines() {
            let (hash, file) = line.split_once("  ").unwrap();
            assert_eq!(hash.len(), 64);
            assert_eq!(product(hash), file.strip_suffix(".bin"));
            assert_eq!(product(&hash[..63]), None);
        }
        let image = Image {
            pid: "02fe",
            bytes: vec![1],
        };
        assert_eq!(image.for_adapter("02fe").unwrap(), [1]);
        assert!(image.for_adapter("02e6").is_err());
    }
}
