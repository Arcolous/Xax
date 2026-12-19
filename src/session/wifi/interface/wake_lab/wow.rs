//! Exercise the driver's WoWLAN suspend path on a dedicated MT7922.
//! A magic packet is a control for beacon retention, never an Xbox trigger.
use super::super::wow::{configured, with_flags};
use super::*;

// linux/nl80211.h
const WOWLAN_TRIGGERS: u16 = 117;
const MAGIC_PKT: u16 = 3;
const PKT_PATTERN: u16 = 4;
const MASK: u16 = 1;
const PATTERN: u16 = 2;
const OFFSET: u16 = 3;

fn suspends(field: &str) -> io::Result<u64> {
    fs::read_to_string(format!("/sys/power/suspend_stats/{field}"))?
        .trim()
        .parse()
        .map_err(io::Error::other)
}

pub(super) fn cycle(phy: u32, stop: &AtomicBool) -> io::Result<()> {
    let success = suspends("success")?;
    let fail = suspends("fail")?;
    let count = || {
        fs::read_to_string(format!(
            "/sys/class/ieee80211/phy{phy}/device/power/wakeup_count"
        ))
    };
    let before = count()?;
    println!(
        "Sleep selection: {}",
        fs::read_to_string("/sys/power/mem_sleep")?.trim()
    );
    println!(
        "Suspend manually within 90 seconds. Wait 5 seconds asleep, then turn on one saved controller. If still asleep after 15 seconds, wake manually. Leave the controller on."
    );
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if stop.load(Ordering::Relaxed) || crate::watch::dongle_present(&crate::usb::adapters()?) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if suspends("fail")? != fail {
            return Err(io::Error::other("kernel reported a failed suspend"));
        }
        let now = suspends("success")?;
        if now != success && !Path::new(power::SLEEP).try_exists()? {
            if now != success + 1 {
                return Err(io::Error::other("expected exactly one suspend"));
            }
            let irq = fs::read_to_string("/sys/power/pm_wakeup_irq").unwrap_or_default();
            println!(
                "Suspend count {success} -> {now}. PCI wake count {} -> {}. Wake IRQ {:?}. These counters alone cannot identify the controller.",
                before.trim(),
                count()?.trim(),
                irq.trim()
            );
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no completed sleep cycle",
            ));
        }
        thread::sleep(power::POLL);
    }
}

pub(super) enum Trigger {
    Magic,
    Association([u8; 22]),
}

impl Trigger {
    fn attributes(&self) -> Attributes {
        let mut flags = Attributes::default();
        match self {
            Self::Magic => flags.put(MAGIC_PKT, &[]),
            Self::Association(header) => {
                // Linux specifies Ethernet data. Test whether MT7922 AP
                // firmware also matches raw frames. Keep subtype, receiver,
                // saved source and BSSID, ignoring flags and duration.
                let mut bytes = *header;
                bytes[1..4].fill(0);
                let mut entry = Attributes::default();
                entry.put(MASK, &[0xf1, 0xff, 0x3f]);
                entry.put(PATTERN, &bytes);
                entry.number(OFFSET, 0);
                let mut list = Attributes::default();
                list.put(1, entry.bytes());
                flags.put(PKT_PATTERN, list.bytes());
            }
        }
        flags
    }
}

fn require_mt7922(device: &Path) -> io::Result<()> {
    if !fs::read_link(device.join("driver"))?.ends_with("mt7921e")
        || !fs::read_to_string(device.join("uevent"))?
            .lines()
            .any(|line| {
                matches!(
                    line,
                    "PCI_ID=14C3:0616" | "PCI_ID=14C3:7922" | "PCI_ID=0B48:7922"
                )
            })
    {
        return Err(io::Error::other("this trial requires an MT7922 on mt7921e"));
    }
    Ok(())
}

pub(super) fn with_trigger<T>(
    nl: &Nl80211,
    phy: u32,
    trigger: &Trigger,
    trial: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    with_flags(nl, phy, &trigger.attributes(), Some(require_mt7922), trial)
}

#[test]
fn pattern_trial_remains_specific_to_mt7922() -> io::Result<()> {
    let device = std::env::temp_dir().join(format!("xax-wow-lab-{}", std::process::id()));
    fs::create_dir(&device)?;
    let driver = device.join("driver");
    let uevent = device.join("uevent");
    fs::write(&uevent, "PCI_ID=14C3:0616\n")?;
    std::os::unix::fs::symlink("other_driver", &driver)?;
    assert!(require_mt7922(&device).is_err());
    fs::remove_file(&driver)?;
    std::os::unix::fs::symlink("mt7921e", &driver)?;
    require_mt7922(&device)?;
    fs::write(&uevent, "PCI_ID=14C3:7961\n")?;
    assert!(require_mt7922(&device).is_err());
    fs::remove_dir_all(device)
}

#[test]
fn raw_pattern_matches_only_the_selected_association_header() {
    let header = *request(A).first_chunk().unwrap();
    let flags = Trigger::Association(header).attributes();
    let entry = get(get(flags.bytes(), PKT_PATTERN).unwrap(), 1).unwrap();
    assert_eq!(number(entry, OFFSET), Some(0));
    let mask = get(entry, MASK).unwrap();
    let bytes = get(entry, PATTERN).unwrap();
    assert_eq!(bytes.len(), 22);
    let matches = |frame: &[u8]| {
        bytes
            .iter()
            .enumerate()
            .all(|(i, b)| mask[i / 8] & (1 << (i % 8)) == 0 || frame[i] == *b)
    };
    assert!(matches(&header));
    assert!(!matches(&request(B)));
    for i in 0..22 {
        let mut altered = header;
        altered[i] ^= 8;
        assert_eq!(matches(&altered), (1..4).contains(&i));
    }
    let mut reply = Attributes::default();
    reply.put(WOWLAN_TRIGGERS, flags.bytes());
    assert!(configured(reply.bytes(), &flags).unwrap());
    assert!(configured(reply.bytes(), &Trigger::Magic.attributes()).is_err());
}
