// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Opt-in two-controller test. Limit the test process to 2.4 GHz Xbox
//! beacons while the selected station stays on its current 5 GHz channel.
use super::*;
use crate::{
    session::wifi::{Role, Start, run},
    status,
};
use std::sync::OnceLock;

// The standalone test and its station watcher must see the same limit.
// Never change the kernel's channel flags or enable a restricted channel.
static PHY: OnceLock<u32> = OnceLock::new();

pub(super) fn restricted(data: &[u8]) -> bool {
    PHY.get()
        .is_some_and(|&phy| number(data, WIPHY) == Some(phy))
}

fn check_inputs(port: &str, xbox: u8, stop: &AtomicBool) -> io::Result<()> {
    let start = Instant::now();
    let mut both = None;
    while start.elapsed() < Duration::from_secs(60) && !stop.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(200));
        let ready = status::read(port).is_ok_and(|s| {
            !s.pairing
                && s.channel == Some(xbox)
                && s.devices
                    .iter()
                    .filter(|d| {
                        d.state == status::State::Connected
                            && d.encrypted
                            && d.wireless.as_ref().is_some_and(|w| w.input_reports > 0)
                    })
                    .count()
                    >= 2
        });
        if !ready {
            both = None;
        } else if both.get_or_insert_with(Instant::now).elapsed() >= Duration::from_secs(3) {
            println!(
                "Both controllers delivered encrypted input on channel {xbox} and stayed connected for three seconds."
            );
            return Ok(());
        }
    }
    Err(io::Error::other(
        "did not confirm two simultaneous controller connections",
    ))
}

#[test]
#[ignore = "use tests/wifi-split.sh with a connected 5 GHz station"]
fn saved_controllers() -> io::Result<()> {
    let name = std::env::var("XAX_TEST_SPLIT_WIFI").unwrap_or_default();
    if !valid_name(&name) {
        return Err(invalid());
    }
    let path = Path::new("/sys/class/net").join(&name);
    let before = connection(&path)?;
    let phy = fs::read_to_string(path.join("phy80211/index"))?;
    PHY.set(phy.trim().parse().map_err(|_| invalid())?).unwrap();
    let live = std::env::var("XAX_TEST_SPLIT_LIVE").as_deref() == Ok("1");
    let survey = Survey::read(&name, Mode::Share, !live)?;
    let plan = survey.plan(&name, Mode::Share, !live)?;
    let Some(wifi) = plan.separate_station else {
        return Err(io::Error::other(
            "need a shareable 5 GHz station and two channel contexts",
        ));
    };
    let [xbox @ (1 | 6 | 11)] = plan.scan[..] else {
        return Err(invalid());
    };
    if !plan.is_go()
        || plan.roam.is_some()
        || plan.setup.adapt.learn
        || connection(&path)? != before
    {
        return Err(super::super::station_changed());
    }
    println!("Split plan verified. Wi-Fi channel {wifi}, Xbox Wireless channel {xbox}.");
    if !live {
        println!("Read-only check. No controller network created.");
        return Ok(());
    }
    crate::check_inputs()?;
    let stop = crate::stop_signals()?;
    signal_hook::flag::register(signal_hook::consts::SIGHUP, stop.clone())?;
    let port = format!("wifi:{name}");
    thread::scope(|scope| {
        let observer = scope.spawn(|| {
            let result = check_inputs(&port, xbox, &stop);
            stop.store(true, Ordering::Relaxed);
            result
        });
        let result = run(
            plan,
            &name,
            (&port, None),
            Start::Automatic,
            false,
            &stop,
            Role::Supplement,
        );
        stop.store(true, Ordering::Relaxed);
        result?;
        observer.join().unwrap()
    })?;
    if connection(&path)? != before {
        return Err(super::super::station_changed());
    }
    check_station(&query(&Nl80211::open()?, before.0)?, Some(frequency(wifi)))?;
    println!("Wi-Fi stayed on channel {wifi} without a carrier change.");
    Ok(())
}
