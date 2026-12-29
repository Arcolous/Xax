// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

//! Acceptance test for externally timed, physical button-to-evdev presses.
//! Each column is a separate run on the same controller and host. See WIFI.md.

const HEADER: &str = "trial,wifi_us,dongle_us,bluetooth_us";
const BLOCK: usize = 200;
const TARGET_US: u64 = 1_000;

fn compare(csv: &str) -> Result<(), String> {
    let mut lines = csv.lines();
    if lines.next() != Some(HEADER) {
        return Err(format!("expected header {HEADER}"));
    }
    let mut times = [[0; BLOCK]; 3];
    let mut count = 0;
    let mut passed = true;
    for line in lines {
        let mut fields = line.split(',');
        let mut read = || fields.next()?.trim().parse::<u64>().ok();
        if read() != Some(count as u64 + 1) {
            return Err(format!("missing or out-of-order trial {}", count + 1));
        }
        for column in &mut times {
            column[count % BLOCK] = read()
                .filter(|&v| v != 0)
                .ok_or_else(|| format!("invalid or missed press at trial {}", count + 1))?;
        }
        if fields.next().is_some() {
            return Err(format!("extra column at trial {}", count + 1));
        }
        count += 1;
        if count % BLOCK != 0 {
            continue;
        }
        for values in &mut times {
            values.sort_unstable();
        }
        for p in [50, 95] {
            let [wifi, dongle, bt] = times.each_ref().map(|t| t[BLOCK * p / 100 - 1]);
            let ok = wifi < bt && wifi.saturating_sub(dongle) <= TARGET_US;
            println!(
                "Run {} p{p} in µs     Wi-Fi {wifi}     dongle {dongle}     Bluetooth {bt}     {}",
                count / BLOCK,
                if ok { "PASS" } else { "FAIL" }
            );
            passed &= ok;
        }
    }
    if count < 5 * BLOCK || count % BLOCK != 0 {
        return Err("provide at least five complete runs of 200 presses per transport".into());
    }
    if !passed {
        return Err("Wi-Fi must beat Bluetooth and be within 1 ms of the dongle or faster at both percentiles in every run".into());
    }
    Ok(())
}

#[test]
#[ignore = "requires a physical latency fixture and XAX_WIFI_LATENCY_CSV"]
fn physical_latency() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var("XAX_WIFI_LATENCY_CSV")?;
    Ok(compare(&std::fs::read_to_string(path)?)?)
}

#[test]
fn rejects_incomplete_trials_ties_and_single_run_tail_regressions() {
    use std::fmt::Write;
    let mut sample = format!("{HEADER}\n");
    for trial in 1..=1000 {
        writeln!(sample, "{trial},5000,4000,8000").unwrap();
    }
    assert!(compare(&sample).is_ok());
    for changed in [
        sample.replacen("5000,4000,8000", "8000,7500,8000", 11),
        sample.replacen("5000,4000,8000", "5001,4000,8000", 11),
        sample.replacen("5000,4000,8000", "0,4000,8000", 1),
        sample.replacen("5000,4000,8000", ",4000,8000", 1),
        sample.replace("999,", "998,"),
        sample.lines().take(1000).collect::<Vec<_>>().join("\n"),
    ] {
        assert!(compare(&changed).is_err());
    }
}
