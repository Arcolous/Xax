use crate::{radio, usb::Adapter};
use std::{
    fs, io,
    process::{Command, Stdio},
};

const CATALOG: &str = include_str!("../packaging/firmware.list");

pub fn catalog_entry(pid: &str) -> Option<[&'static str; 3]> {
    CATALOG
        .lines()
        .filter(|line| !line.starts_with('#'))
        .find_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            if fields.next()? != pid {
                return None;
            }
            Some([fields.next()?, fields.next()?, fields.next()?])
        })
}

pub fn load(adapter: &Adapter, download: bool) -> io::Result<Vec<u8>> {
    let path = adapter.firmware();
    let [member, digest, url] = catalog_entry(&adapter.pid)
        .ok_or_else(|| io::Error::other("missing adapter firmware catalog entry"))?;
    let local = fs::read(&path).and_then(|bytes| {
        if crate::trust::fingerprint(&bytes) != digest {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "firmware checksum mismatch",
            ));
        }
        Ok(bytes)
    });
    let image = match local {
        Ok(image) => image,
        Err(error)
            if download
                && matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
        {
            eprintln!(
                "Fetching verified Microsoft firmware for adapter {}",
                adapter.pid
            );
            let output = Command::new("bash")
                .args([
                    "-c",
                    include_str!("../packaging/fetch-firmware.sh"),
                    "xax-firmware",
                    member,
                    digest,
                    url,
                ])
                .stderr(Stdio::inherit())
                .output()?;
            if !output.status.success() {
                return Err(io::Error::other(format!(
                    "firmware download for {} failed ({})",
                    adapter.pid, output.status
                )));
            }
            output.stdout
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("{}: {error}", path.display()),
            ));
        }
    };
    radio::firmware_parts(&image)?;
    Ok(image)
}
