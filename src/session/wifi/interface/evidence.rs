// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Compare a single Linux suspend with the wake sources of the selected
//! device. Neither an IRQ nor a device event identifies a particular frame.
use nix::{sys::time::TimeValLike, time::ClockId};
use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

pub(super) struct Before {
    device: PathBuf,
    success: u64,
    fail: u64,
    mode: Option<String>,
    events: Option<u64>,
    irqs: Vec<u32>,
    upstream: Vec<u32>,
    sleep_ms: Option<i64>,
}

pub(super) struct Report {
    before: Before,
    events: Option<u64>,
    irq: Option<u32>,
    sleep_ms: Option<i64>,
}

fn count(path: &Path) -> io::Result<u64> {
    fs::read_to_string(path)
        .and_then(|s| s.trim().parse().map_err(io::Error::other))
        .map_err(|e| io::Error::new(e.kind(), format!("cannot read {}: {e}", path.display())))
}

fn irq(path: &Path) -> Option<u32> {
    u32::try_from(count(path).ok()?).ok().filter(|&n| n != 0)
}

// With MSI-X, the "irq" file can still name an unused legacy interrupt.
fn irqs(device: &Path) -> Vec<u32> {
    let mut vectors: Vec<u32> = fs::read_dir(device.join("msi_irqs"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&n| n != 0)
        .collect();
    if vectors.is_empty() {
        vectors.extend(irq(&device.join("irq")));
    }
    vectors
}

// CLOCK_BOOTTIME includes time suspended. CLOCK_MONOTONIC excludes it.
fn total_sleep_ms() -> Option<i64> {
    let boot = ClockId::CLOCK_BOOTTIME.now().ok()?;
    Some((boot - ClockId::CLOCK_MONOTONIC.now().ok()?).num_milliseconds())
}

impl Before {
    // Sample only between enabling and restoring wake. Linux can expose
    // an empty power/wakeup_count while wakeup is disabled.
    pub(super) fn capture(phy: u32) -> io::Result<Self> {
        Self::read(Path::new("/sys"), super::wow::wake_device(phy)?)
    }

    pub(super) fn read(sys: &Path, device: PathBuf) -> io::Result<Self> {
        let power = sys.join("power");
        if let Ok(test) = fs::read_to_string(power.join("pm_test"))
            && !test.split_whitespace().any(|s| s == "[none]")
        {
            return Err(io::Error::other("kernel suspend testing is active"));
        }
        let mode = fs::read_to_string(power.join("mem_sleep"))
            .ok()
            .and_then(|s| {
                s.split_whitespace()
                    .find_map(|m| Some(m.strip_prefix('[')?.strip_suffix(']')?.to_owned()))
            });
        let devices = sys.join("devices");
        Ok(Self {
            success: count(&power.join("suspend_stats/success"))?,
            fail: count(&power.join("suspend_stats/fail"))?,
            mode,
            events: count(&device.join("power/wakeup_count")).ok(),
            irqs: irqs(&device),
            upstream: device
                .ancestors()
                .skip(1)
                .take_while(|p| p.starts_with(&devices))
                .flat_map(irqs)
                .collect(),
            device,
            sleep_ms: total_sleep_ms(),
        })
    }

    pub(super) fn finish(self) -> io::Result<Report> {
        self.check(Path::new("/sys/power"))
    }

    pub(super) fn check(self, power: &Path) -> io::Result<Report> {
        let success = count(&power.join("suspend_stats/success"))?;
        let fail = count(&power.join("suspend_stats/fail"))?;
        if fail != self.fail || self.success.checked_add(1) != Some(success) {
            return Err(io::Error::other(format!(
                "expected one successful suspend and no failures (success {} -> {success}, fail {} -> {fail})",
                self.success, self.fail
            )));
        }
        Ok(Report {
            events: count(&self.device.join("power/wakeup_count")).ok(),
            irq: irq(&power.join("pm_wakeup_irq")),
            sleep_ms: self
                .sleep_ms
                .zip(total_sleep_ms())
                .map(|(a, b)| (b - a).max(0)),
            before: self,
        })
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let before = &self.before;
        write!(f, "Linux completed one suspend")?;
        if let Some(mode) = &before.mode {
            write!(f, ", {mode} selected")?;
        }
        if let Some(ms) = self.sleep_ms {
            write!(f, ", about {ms} ms asleep")?;
        }
        write!(f, ". Wi-Fi wake events ")?;
        match (before.events, self.events) {
            (Some(a), Some(b)) if b >= a => write!(f, "{a} -> {b}")?,
            (Some(_), Some(_)) => write!(f, "counter reset")?,
            _ => write!(f, "unavailable")?,
        }
        let Some(irq) = self.irq else {
            return write!(f, ". Wake IRQ unknown.");
        };
        let source = if before.irqs.contains(&irq) {
            "matches a Wi-Fi device IRQ"
        } else if before.upstream.contains(&irq) {
            "matches an upstream device, source uncertain"
        } else if before.irqs.is_empty() {
            "cannot be compared to this device"
        } else {
            "differs from the Wi-Fi device IRQs"
        };
        write!(f, ". Wake IRQ {irq} {source}.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_a_real_single_cycle_and_compare_optional_wake_evidence() -> io::Result<()> {
        let sys = std::env::temp_dir().join(format!("xax-wifi-evidence-{}", std::process::id()));
        let device = sys.join("devices/bridge/card");
        let power = sys.join("power");
        let success = power.join("suspend_stats/success");
        let fail = power.join("suspend_stats/fail");
        let events = device.join("power/wakeup_count");
        fs::create_dir(&sys)?;
        fs::create_dir_all(device.join("power"))?;
        fs::create_dir_all(power.join("suspend_stats"))?;
        let capture = || Before::read(&sys, device.clone());
        assert!(capture().is_err());
        fs::write(&success, "6\n")?;
        fs::write(&fail, "1")?;
        fs::write(power.join("pm_test"), "none [devices] freezer")?;
        assert!(capture().is_err());
        fs::write(power.join("pm_test"), "[none] devices freezer")?;
        for (s, f) in [(6, 1), (8, 1), (7, 2), (5, 1)] {
            let before = capture()?;
            fs::write(&success, s.to_string())?;
            fs::write(&fail, f.to_string())?;
            assert!(before.check(&power).is_err());
            fs::write(&success, "6")?;
            fs::write(&fail, "1")?;
        }
        fs::write(&events, "\n")?;
        let before = capture()?;
        fs::write(&success, "7")?;
        let report = before.check(&power)?.to_string();
        assert!(report.contains("events unavailable"));
        assert!(report.contains("IRQ unknown"));

        fs::write(power.join("mem_sleep"), "s2idle [deep]\n")?;
        fs::write(device.join("irq"), "14")?;
        fs::write(&events, "8")?;
        let before = capture()?;
        fs::write(&success, "8")?;
        fs::write(&events, "0")?;
        fs::write(power.join("pm_wakeup_irq"), "14")?;
        let report = before.check(&power)?.to_string();
        assert!(report.contains("counter reset"));
        assert!(report.contains("matches a Wi-Fi"));

        fs::write(sys.join("devices/bridge/irq"), "32")?;
        fs::create_dir(device.join("msi_irqs"))?;
        for vector in ["150", "152"] {
            fs::write(device.join("msi_irqs").join(vector), "msix")?;
        }
        for (irq, expected) in [
            ("152", "matches a Wi-Fi"),
            ("32", "upstream"),
            ("14", "differs"),
            ("0", "unknown"),
        ] {
            fs::write(&success, "7")?;
            fs::write(&events, "0")?;
            let before = capture()?;
            fs::write(&success, "8")?;
            fs::write(&events, "1")?;
            fs::write(power.join("pm_wakeup_irq"), irq)?;
            let report = before.check(&power)?.to_string();
            assert!(report.contains("deep selected"));
            assert!(report.contains("events 0 -> 1"));
            assert!(report.contains(expected));
        }
        fs::remove_dir_all(sys)
    }
}
