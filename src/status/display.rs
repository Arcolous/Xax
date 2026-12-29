// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Arcolous <talentboar@proton.me>

use super::{
    Adapter, Battery, Endpoint, History, PaddleInput, PairingFeedback, UNCERTIFIED_DEVICE, Wireless,
};
use std::fmt;
use std::io::{self, Write};

impl fmt::Display for PairingFeedback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Verifying => write!(f, "Verifying device…"),
            Self::AwaitingApproval => write!(f, "Pairing needs your approval."),
            Self::Denied => write!(f, "Pairing denied."),
            Self::Paired { slot, name } => write!(f, "Paired {name} in slot {slot}."),
            Self::TimedOut => write!(f, "Pairing timed out."),
            Self::Cancelled => write!(f, "Pairing cancelled."),
            Self::Failed => write!(f, "Pairing failed before the device connected."),
        }
    }
}

fn duration(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s:02}s"),
        _ => format!("{h}h {m:02}m {s:02}s"),
    }
}

impl fmt::Display for super::ChannelReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RepeatedLoss => "repeated link loss",
            Self::WakeGaps => "wake gaps before link loss",
            Self::AudioDelivery => "sustained audio loss",
        })
    }
}

impl Adapter {
    pub(super) fn display(&self, out: &mut impl Write, selected: Option<u8>) -> io::Result<()> {
        if let Some(id) = &self.product_id {
            writeln!(out, "{}  [045e:{id}]", self.name)?;
        } else {
            writeln!(out, "{}", self.name)?;
        }
        if let Some(version) = &self.driver_version {
            if self.version_mismatch {
                writeln!(
                    out,
                    "  Version mismatch · driver {version} · CLI {}",
                    crate::VERSION
                )?;
            } else if selected.is_some() {
                writeln!(out, "  Driver {version}")?;
            }
        }
        write!(out, "  Port {}  ·  ", self.port)?;
        if let Some(state) = &self.wifi_service {
            return writeln!(out, "{state}");
        }
        let Some(snapshot) = &self.snapshot else {
            writeln!(out, "Status unavailable")?;
            if let Some(error) = &self.error {
                writeln!(out, "  {error}")?;
            }
            return Ok(());
        };
        write!(out, "Online  ·  Pairing window ")?;
        if snapshot.pairing {
            write!(out, "open ({}s left)", snapshot.pairing_seconds)?;
        } else {
            write!(out, "closed")?;
        }
        writeln!(out, "  ·  {} connected", snapshot.connected)?;
        let rumble = if snapshot.global_rumble { "on" } else { "off" };
        write!(out, "  Global rumble {rumble}")?;
        match snapshot.transport {
            Some(super::Transport::Wifi) => write!(out, "  ·  Linux Wi-Fi")?,
            Some(super::Transport::DirectUsb) => write!(out, "  ·  Direct USB")?,
            None => {}
        }
        if let Some(channel) = snapshot.channel {
            write!(out, "  ·  Channel {channel}")?;
        }
        writeln!(out)?;
        let detail = selected.is_some();
        if detail {
            if let Some(timing) = snapshot.input_timing {
                write!(
                    out,
                    "  Session peaks · input loop work {} µs",
                    timing.max_work_us
                )?;
                if let Some(us) = timing.max_queue_us {
                    write!(out, " · monitor queue {us} µs")?;
                }
                writeln!(out)?;
            }
            if let Some(passive) = snapshot.passive_channel {
                let quality = match passive.quality {
                    Some(super::ChannelQuality::Stable) => "stable",
                    Some(super::ChannelQuality::Degraded) => "degraded",
                    None => "learning",
                };
                writeln!(
                    out,
                    "  Passive channel optimization · {quality} · shared channel fixed"
                )?;
                writeln!(
                    out,
                    "  Wake gaps in {} of {} windows · {} link losses",
                    passive.stalled_windows, passive.windows, passive.link_losses
                )?;
            }
            if let Some(optimizer) = &snapshot.channel_optimization {
                writeln!(out, "  Automatic channel optimization enabled")?;
                if let Some(change) = optimizer.last_change {
                    writeln!(
                        out,
                        "  Last switch  {} → {} · {} ago · {}",
                        change.from_channel,
                        change.to_channel,
                        elapsed(change.ms_ago),
                        change.reason
                    )?;
                }
            }
            if let Some(usb) = snapshot.usb {
                writeln!(
                    out,
                    "  USB errors   WLAN {} · Command {} · Write {} · Control {}",
                    usb.wlan_read_errors,
                    usb.command_read_errors,
                    usb.write_errors,
                    usb.control_errors
                )?;
                writeln!(out, "  USB resets   {}", usb.resets)?;
            } else if self.product_id.is_some() && snapshot.transport.is_none() {
                writeln!(
                    out,
                    "  Wireless diagnostics unavailable. Update the running driver."
                )?;
            }
        }
        if let Some(seconds) = snapshot.pairing_resync_seconds {
            writeln!(out, "  {}", super::RetryAction::Resync.prompt(seconds))?;
        } else if let Some(seconds) = snapshot.pairing_restart_seconds {
            writeln!(out, "  {}", super::RetryAction::Restart.prompt(seconds))?;
        } else if let Some(feedback) = &snapshot.pairing_feedback {
            writeln!(out, "  {feedback}")?;
        }
        if snapshot.devices.is_empty() {
            if let Some(slot) = selected {
                writeln!(out, "\n  Slot {slot} is empty.")?;
                if let Some(previous) = snapshot.offline.iter().find(|d| d.slot == slot) {
                    previous.history.display(out)?;
                }
            }
            return Ok(());
        }
        writeln!(out)?;
        for d in &snapshot.devices {
            let slot = d.slot;
            write!(out, "  [{slot}] ")?;
            if let Some(name) = &d.nickname {
                write!(out, "{name} - ")?;
            }
            d.endpoint.heading(out, detail)?;
            if detail {
                writeln!(out, "\n      Status       {:?}", d.state)?;
                write!(out, "      Link         Xbox Wireless")?;
                if let Some(v) = d.authentication {
                    write!(out, " · GIP v{v}")?;
                }
                let encryption = if d.encrypted {
                    "encrypted"
                } else {
                    "encryption pending"
                };
                writeln!(out, " · {encryption}")?;
                writeln!(out, "      Linked for   {}", duration(d.associated_seconds))?;
                if let Some(enabled) = d.accessory_keep_awake {
                    let state = if enabled { "on" } else { "off" };
                    writeln!(out, "      Keep awake   {state} during accessory use")?;
                }
                match d.signal_dbm {
                    Some(dbm) => {
                        write!(out, "      Signal       ~{dbm} dBm")?;
                        if let Some(sample) =
                            d.wireless.as_ref().and_then(|w| w.signal_history.last())
                        {
                            write!(out, " · {} ago", elapsed(sample.ms_ago))?;
                        }
                        writeln!(out)?;
                    }
                    None => writeln!(out, "      Signal       Unavailable")?,
                }
            } else {
                write!(out, " · {:?}", d.state)?;
                if let Some(dbm) = d.signal_dbm {
                    write!(out, " · ~{dbm} dBm")?;
                }
                if let Some(rate) = d.wireless.as_ref().and_then(|w| w.wifi_polling.as_ref()) {
                    write!(
                        out,
                        " · {:.1} Hz wake · {:.1} Hz input",
                        rate.wake_hz, rate.report_hz
                    )?;
                }
            }
            d.endpoint.display(out, detail, d.rumble_enabled)?;
            if let Some(enabled) = d.chatpad_enabled {
                let state = if enabled { "on" } else { "off" };
                writeln!(out, "      {UNCERTIFIED_DEVICE} · Chatpad {state}")?;
            }
            if let Some(approval) = &d.approval {
                let request = &approval.request;
                writeln!(out, "      {}", approval.kind.advice())?;
                writeln!(out, "      xax approve {request} --port {}", self.port)?;
                writeln!(out, "      xax deny {request} --port {}", self.port)?;
            }
            if detail && let Some(wireless) = &d.wireless {
                wireless.display(out)?;
            }
            for acc in &d.accessories {
                write!(out, "    [{slot}.{}] ", acc.index)?;
                acc.heading(out, detail)?;
                if detail {
                    writeln!(out)?;
                }
                acc.display(out, detail, d.rumble_enabled)?;
            }
        }
        Ok(())
    }
}

impl Battery {
    pub(crate) fn kind(&self) -> &'static str {
        if self.rechargeable {
            "rechargeable"
        } else {
            "standard"
        }
    }

    pub(crate) fn charge(&self) -> &'static str {
        match self.charging {
            Some(true) => "charging",
            Some(false) => "not charging",
            None if self.charge_error => "charge error",
            None => "charge state unknown",
        }
    }
}

impl Endpoint {
    fn heading(&self, out: &mut impl Write, detail: bool) -> io::Result<()> {
        let name = if self.name.is_empty() {
            "Wireless device"
        } else {
            &self.name
        };
        if !detail && let (Some(v), Some(p)) = (&self.vendor_id, &self.product_id) {
            // Generic device names already end in the VID:PID.
            let name = name.strip_suffix(&format!(" ({v}:{p})")).unwrap_or(name);
            return write!(out, "{name}  [{v}:{p}]");
        }
        write!(out, "{name}")
    }

    fn display(&self, out: &mut impl Write, detail: bool, rumble_enabled: bool) -> io::Result<()> {
        if !detail {
            if let Some(b) = &self.battery {
                write!(out, " · ~{}%", b.percent)?;
                if b.charging == Some(true) || b.charge_error {
                    write!(out, " ({})", b.charge())?;
                }
            }
            if let Some(path) = &self.event_path {
                write!(
                    out,
                    " · {}",
                    path.strip_prefix("/dev/input/").unwrap_or(path)
                )?;
            }
            if let Some(id) = &self.control_id {
                write!(out, " · Control ID {id}")?;
            }
            return writeln!(out);
        }
        if let Some(path) = &self.event_path {
            writeln!(out, "      Input        {path}")?;
        }
        if let (Some(v), Some(p), Some(f)) = (&self.vendor_id, &self.product_id, &self.firmware) {
            writeln!(out, "      Device ID    {v}:{p}")?;
            writeln!(out, "      Firmware     {f}")?;
        }
        if let Some(b) = &self.battery {
            writeln!(
                out,
                "      Battery      ~{}% · {} · {}",
                b.percent,
                b.kind(),
                b.charge()
            )?;
        }
        if let Some(seconds) = self.last_activity_seconds_ago {
            writeln!(out, "      Last input   {} ago", duration(seconds))?;
        } else if self.capabilities.is_some() {
            writeln!(out, "      Last input   None yet")?;
        }
        if let Some(c) = &self.capabilities {
            let yes = |v| if v { "yes" } else { "no" };
            writeln!(
                out,
                "      Controls     Rumble {} · Paddles {} · Share {}",
                if !c.rumble {
                    "unsupported"
                } else if rumble_enabled {
                    "on"
                } else {
                    "off"
                },
                match c.paddle_input {
                    Some(PaddleInput::Pending) => "pending",
                    Some(PaddleInput::Acknowledged) => "acknowledged, awaiting input",
                    Some(PaddleInput::Unconfirmed) => "unconfirmed",
                    Some(PaddleInput::Observed) => "input received",
                    None => yes(c.paddles),
                },
                yes(c.share)
            )?;
            if c.wheel_force {
                writeln!(out, "      Wheel        Force feedback")?;
            }
            if c.flight_leds {
                writeln!(out, "      Flight stick Adjustable LEDs")?;
            }
        }
        match self.profile {
            Some(0) => writeln!(out, "      Profile      Default")?,
            Some(n) => writeln!(out, "      Profile      {n}")?,
            None => {}
        }
        if let Some(a) = &self.audio {
            let state = |v| if v { "active" } else { "inactive" };
            writeln!(
                out,
                "      Audio        Playback {} · Microphone {}",
                state(a.playback),
                state(a.microphone)
            )?;
            if a.missing_volume {
                writeln!(
                    out,
                    "      Volume       Missing report · using read-only defaults"
                )?;
                writeln!(
                    out,
                    "                   Speaker 50% · Balance 50% · Microphone 100%"
                )?;
            }
            if a.microphone_stalled {
                writeln!(
                    out,
                    "      Microphone   Stalled · no valid capture for 10 seconds"
                )?;
            }
        }
        if let Some(id) = &self.control_id {
            writeln!(out, "      Control ID   {id}")?;
        }
        Ok(())
    }
}

fn elapsed(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms} ms"),
        1000..60000 => format!("{}.{:03} s", ms / 1000, ms % 1000),
        _ => duration(ms / 1000),
    }
}

fn age(ms: Option<u64>) -> String {
    ms.map_or_else(|| "None yet".into(), |ms| format!("{} ago", elapsed(ms)))
}

impl Wireless {
    fn display(&self, out: &mut impl Write) -> io::Result<()> {
        if self.signal_history.len() > 1 {
            write!(out, "      RSSI (dBm)  ")?;
            for sample in &self.signal_history {
                write!(out, " {}", sample.dbm)?;
            }
            writeln!(out, "  (oldest first)")?;
        }
        writeln!(
            out,
            "      Last packet  {} · {} received",
            age(self.last_packet_ms_ago),
            self.packets
        )?;
        writeln!(
            out,
            "      Last report  {} · {} delivered",
            age(self.last_report_ms_ago),
            self.input_reports
        )?;
        if let Some(size) = self.input_size_mismatch {
            writeln!(
                out,
                "      Wrong size   {} reports rejected · last {} bytes · advertised {} bytes",
                size.count, size.received, size.advertised
            )?;
        }
        if let (Some(last), Some(max)) = (self.report_interval_us, self.max_report_interval_us) {
            writeln!(
                out,
                "      Report gap   {:.3} ms latest · {:.3} ms longest",
                last as f64 / 1000.,
                max as f64 / 1000.
            )?;
        }
        if let Some(rate) = &self.wifi_polling {
            writeln!(
                out,
                "      Wi-Fi rate   {:.1} Hz wake · {:.1} Hz input over {:.1} s",
                rate.wake_hz,
                rate.report_hz,
                rate.window_ms as f64 / 1000.
            )?;
            writeln!(
                out,
                "      Wake gaps    {:.2} ms p50 · {:.2} ms p95 · {:.2} ms max (n={})",
                rate.p50_us as f64 / 1000.,
                rate.p95_us as f64 / 1000.,
                rate.max_us as f64 / 1000.,
                rate.intervals
            )?;
        }
        if let Some(dropped) = self
            .dropped_audio_periods
            .filter(|&n| n > 0 || self.audio_delivery.is_some())
        {
            write!(
                out,
                "      Audio        Dropped playback periods · {dropped}"
            )?;
            if let Some(a) = &self.audio_delivery {
                write!(
                    out,
                    " · {} submitted · {} with rumble",
                    a.submitted, a.with_rumble
                )?;
            }
            writeln!(out)?;
            if let Some(a) = &self.audio_delivery
                && (a.stereo_acked != 0 || a.stereo_unacked != 0)
            {
                writeln!(
                    out,
                    "      Stereo TX    {} acknowledged · {} unacknowledged · {} sent between wakes",
                    a.stereo_acked, a.stereo_unacked, a.stereo_assisted
                )?;
            }
            if dropped > 0
                && let Some(a) = &self.audio_delivery
            {
                writeln!(
                    out,
                    "                   {} superseded · {} expired · {} queue full · {} oversized",
                    a.superseded, a.expired, a.queue_full, a.oversized
                )?;
            }
        }
        if let Some(d) = &self.driver_delay {
            writeln!(
                out,
                "      Driver delay {} µs p50 · {} µs p95 · {} µs max (n={})",
                d.p50_us, d.p95_us, d.max_us, d.samples
            )?;
        }
        self.history.display(out)
    }
}

impl History {
    fn display(&self, out: &mut impl Write) -> io::Result<()> {
        if !self.health_history.is_empty() {
            let wifi = self.health_history.iter().any(|s| s.wake_hz.is_some());
            writeln!(
                out,
                "      Health history (newest first, maximum gaps and driver delay)"
            )?;
            write!(
                out,
                "             Age  Span s   Ch  dBm  Input Hz  Gap ms  Delay µs"
            )?;
            if wifi {
                write!(out, "  Wake Hz  Gap ms")?;
            }
            writeln!(out)?;
            let gap = |us: Option<u64>| {
                us.map_or_else(|| "-".into(), |us| format!("{:.2}", us as f64 / 1000.))
            };
            for s in &self.health_history {
                write!(
                    out,
                    "      {:>10} {:7.1} {:4} {:>4} {:9.1} {:>7} {:>9}",
                    elapsed(s.ms_ago),
                    s.window_ms as f64 / 1000.,
                    s.channel,
                    s.signal_dbm.map_or_else(|| "-".into(), |v| v.to_string()),
                    s.report_hz,
                    gap(s.max_report_interval_us),
                    s.max_driver_delay_us
                        .map_or_else(|| "-".into(), |v| v.to_string()),
                )?;
                if let Some(rate) = s.wake_hz {
                    write!(out, " {rate:8.1} {:>7}", gap(s.max_wake_interval_us))?;
                }
                writeln!(out)?;
            }
        }
        writeln!(out, "      Reconnects   {}", self.reconnects)?;
        if let Some(r) = self.last_reconnect {
            writeln!(
                out,
                "      Last return  Associated in {} · ready in {}",
                elapsed(r.association_ms),
                elapsed(r.ready_ms)
            )?;
            if let Some(gap) = r.input_gap_ms {
                writeln!(out, "      Input gap    {} across reconnect", elapsed(gap))?;
            }
        }
        for (i, loss) in self.recent_disconnects.iter().enumerate() {
            let label = if i == 0 { "Last drop" } else { "Earlier" };
            write!(out, "      {label:13}{} ago", elapsed(loss.ms_ago))?;
            if let Some(channel) = loss.channel {
                write!(out, " · ch {channel}")?;
            }
            writeln!(out, " · slot {} · {}", loss.slot, loss.reason)?;
            if let (Some(dbm), Some(age)) = (loss.signal_dbm, loss.signal_age_ms) {
                writeln!(
                    out,
                    "                   ~{dbm} dBm sampled {} before disconnect",
                    elapsed(age)
                )?;
            }
            if let Some(packet) = loss.packet_age_ms {
                write!(out, "                   Packet age {}", elapsed(packet))?;
                if let Some(report) = loss.report_age_ms {
                    write!(out, " · report age {}", elapsed(report))?;
                }
                writeln!(out)?;
            }
            if let Some(rate) = &loss.wifi_polling {
                writeln!(
                    out,
                    "                   Before loss · {:.1} Hz wake · {:.1} Hz input over {:.1} s · {:.2} ms p95 wake gap",
                    rate.wake_hz,
                    rate.report_hz,
                    rate.window_ms as f64 / 1000.,
                    rate.p95_us as f64 / 1000.
                )?;
            }
        }
        Ok(())
    }
}
