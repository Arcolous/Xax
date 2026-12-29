//! GIP stereo/mono PCM over the wireless adapter's 8-ms audio queue.
mod desktop;
use desktop::Desktop;
use std::{
    io::{self, Error},
    time::{Duration, Instant},
};

pub(crate) const INTERVAL: Duration = Duration::from_millis(8);
const RETRY: Duration = Duration::from_secs(1);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) fn is_48khz_stereo_period(bytes: usize) -> bool {
    Format {
        rate: 48000,
        channels: 2,
    }
    .accepts_render(bytes)
}

// The beginning of the skipped period is the natural continuation of
// the previous one. Blend it into the next 2 ms of stereo S16LE without
// changing the packet length, channel balance or the playback clock.
pub(crate) fn join_stereo(skipped: &[u8], next: &mut [u8]) {
    const FRAMES: usize = 96;
    const LAST: i32 = (FRAMES - 1) as i32;
    let (from, _) = skipped.as_chunks::<2>();
    let (to, _) = next.as_chunks_mut::<2>();
    for (i, (&a, b)) in from.iter().zip(to).take(2 * FRAMES).enumerate() {
        let w = (i / 2) as i32; // Both channels of a frame use the same weight.
        let prior = i32::from(i16::from_le_bytes(a));
        let current = i32::from(i16::from_le_bytes(*b));
        let mixed = (prior * (LAST - w) + current * w) / LAST;
        *b = (mixed as i16).to_le_bytes();
    }
}

#[derive(Clone, Copy)]
struct Format {
    rate: u32,
    channels: usize,
}
impl Format {
    fn decode(value: u8) -> Option<Self> {
        let n = value.checked_sub(1)?;
        let rate =
            *[8000, 12000, 16000, 20000, 24000, 32000, 40000, 48000].get(usize::from(n / 2))?;
        Some(Self {
            rate,
            channels: usize::from(n % 2) + 1,
        })
    }
    fn frame(self) -> usize {
        self.channels * 2
    }
    fn period(self) -> usize {
        self.rate as usize * self.frame() * 8 / 1000
    }
    fn accepts_render(self, bytes: usize) -> bool {
        bytes.abs_diff(self.period()) <= self.frame() && bytes.is_multiple_of(self.frame())
    }
    fn accepts_capture(self, bytes: usize) -> bool {
        // The Series jack delivers 190 to 192 frames at 24 kHz while
        // still requesting 384 stereo frames at 48 kHz. Check the two
        // directions independently and never forward partial samples.
        let shortest = (self.rate as usize * 190 / 24000) * self.frame();
        bytes.is_multiple_of(self.frame()) && (shortest..=self.period()).contains(&bytes)
    }
}

pub enum Action {
    Configure(Vec<u8>),
    Start,
    Volume([u8; 8]),
    Render(Vec<u8>),
}
pub struct Audio {
    pub mixer: crate::accessory::Mixer,
    formats: Vec<[u8; 2]>,
    selected: [u8; 2],
    chat: bool,
    jack: bool,
    setup_gain: bool,
    awaiting_format: bool,
    format_probe: bool,
    attempts: u8,
    due: Instant,
    running: bool,
    started: bool,
    missing_volume: bool,
    capture_due: Option<Instant>,
    microphone_stalled: bool,
    next_render: Instant,
    flow: usize,
    desktop: Option<Desktop>,
}
impl Audio {
    pub fn new(data: &[u8], device: (u16, u16), now: Instant) -> Option<Self> {
        let chat = device == (0x045e, 0x0111);
        let formats: Vec<_> = data
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .filter(|v| *v != [0, 0] && v.iter().all(|f| *f <= 16))
            .filter(|v| !chat || matches!(v, [9, 9] | [5, 5]))
            .collect();
        let selected = *formats.first()?;
        Some(Self {
            mixer: Default::default(),
            formats,
            selected,
            chat,
            jack: device == (0x045e, 0x02f6),
            setup_gain: false,
            awaiting_format: false,
            format_probe: false,
            attempts: 0,
            due: now,
            running: false,
            started: false,
            missing_volume: false,
            capture_due: None,
            microphone_stalled: false,
            next_render: now,
            flow: 0,
            desktop: None,
        })
    }

    pub fn control(&mut self, data: &[u8], now: Instant) -> Option<Action> {
        let reply = match (self.chat, data) {
            (true, [1, 4]) => Some([9, 9]),
            (true, [1, 5]) => Some([5, 5]),
            (false, [2, capture, render]) => Some([*capture, *render]),
            _ => None,
        };
        if let Some(value) = reply {
            if !self.awaiting_format || !self.formats.contains(&value) {
                return None;
            }
            self.awaiting_format = false;
            if self.selected != value {
                self.selected = value;
                self.due = now;
                return None;
            }
            self.running = true;
            self.flow = Format::decode(value[1]).map_or(0, Format::period);
            self.attempts = 1;
            self.due = now + Duration::from_millis(500);
            return Some(Action::Start);
        }
        // The original mono headset reports physical controls without write flags.
        let legacy;
        let volume = if self.chat
            && let [0, flags, _, speaker @ 0..=100, mic @ 0..=100] = *data
        {
            legacy = [3, flags & 7, speaker, 100, mic, 0, 0, 0];
            &legacy[..]
        } else {
            data
        };
        if self.running && self.mixer.update(volume) {
            self.missing_volume = false;
            // A volume change is not evidence that the microphone recovered.
            if self.selected[0] != 0 && !self.microphone_stalled {
                self.capture_due.get_or_insert(now + CAPTURE_TIMEOUT);
            }
            self.start_stream(now);
        }
        None
    }

    fn start_stream(&mut self, now: Instant) {
        if !self.started {
            self.started = true;
            self.next_render = now;
        }
    }

    pub fn mixer_info(&self) -> Result<String, &'static str> {
        if self.missing_volume {
            Ok(
                "No volume report · read-only defaults · speaker=50 balance=50 microphone=100"
                    .into(),
            )
        } else {
            self.mixer.info()
        }
    }

    pub fn mixer_request(
        &mut self,
        name: &str,
        value: &str,
        now: Instant,
    ) -> Result<[u8; 8], &'static str> {
        let stereo = Format::decode(self.selected[1]).is_some_and(|f| f.channels == 2);
        let request = self.mixer.set(name, value, stereo, now)?;
        if matches!(name, "speaker" | "microphone") {
            self.setup_gain = false;
        }
        Ok(request)
    }
    pub fn attach(&mut self, address: String, model: &str, owner: u64, now: Instant) {
        // Use a stable desktop profile without publishing a device serial.
        let digest = openssl::sha::sha256(&owner.to_le_bytes());
        let profile = crate::hex(&digest[..10]);
        self.desktop = Some(Desktop::new(address, model, profile, now));
        self.setup_gain = self.jack;
    }

    #[cfg(test)]
    pub(crate) fn attach_test_pipes(
        &mut self,
        capture: Option<std::fs::File>,
        playback: Option<std::fs::File>,
        now: Instant,
    ) {
        self.desktop = Some(Desktop::from_pipes(capture, playback, now));
    }

    pub fn capture(&mut self, data: &[u8], now: Instant) {
        let Some((rate, samples)) = data.split_first_chunk::<2>() else {
            return;
        };
        let [capture, render] = self.selected.map(Format::decode);
        if !self.running
            || !capture.map_or(samples.is_empty(), |f| f.accepts_capture(samples.len()))
        {
            return;
        }
        if !self.started {
            // MS-GIPUSB 2.2.11. Capture can precede the first volume
            // report. Keep the controls read-only until a real one arrives.
            self.missing_volume = true;
            eprintln!(
                "Headset capture started without volume information. Using read-only defaults."
            );
        }
        if capture.is_some() {
            self.microphone_stalled = false;
            self.capture_due = Some(now + CAPTURE_TIMEOUT);
        }
        if let Some(desktop) = &mut self.desktop
            && !samples.is_empty()
        {
            desktop.capture(samples, now);
        }
        if let Some(format) = render {
            let bytes = usize::from(u16::from_le_bytes(*rate));
            if format.accepts_render(bytes) {
                self.flow = bytes;
            }
        }
        // Capture confirms START even if the volume report hasn't arrived.
        self.start_stream(now);
    }

    pub fn status(&self) -> crate::status::Audio {
        let (microphone, playback) = self
            .desktop
            .as_ref()
            .map_or((false, false), Desktop::streams);
        crate::status::Audio {
            microphone: self.started && microphone && !self.microphone_stalled,
            playback: self.started && playback,
            missing_volume: self.missing_volume,
            microphone_stalled: self.microphone_stalled,
        }
    }

    pub fn render_deadline(&self) -> Option<Instant> {
        (self.started && self.flow != 0 && self.desktop.is_some()).then_some(self.next_render)
    }

    // A silent speaker still consumes a render period every 8 ms.
    // Only a negotiated capture-only stream can lend the command path
    // to a temporary Wi-Fi reply station.
    pub(crate) fn capture_only(&self) -> bool {
        self.started && self.selected[1] == 0
    }

    pub(crate) fn stereo_playback(&self) -> bool {
        self.render_deadline().is_some() && is_48khz_stereo_period(self.flow)
    }

    pub(crate) fn use_playback_rate(&self, joining: bool) -> bool {
        self.stereo_playback() || (!joining && self.chat && self.render_deadline().is_some())
    }

    fn format_request(&self) -> Vec<u8> {
        let [capture, render] = self.selected;
        if self.chat {
            vec![1, if capture == 9 { 4 } else { 5 }]
        } else {
            vec![2, capture, render]
        }
    }

    // A lost format request and a lost response look the same. An unused
    // host-managed poll can repeat the selected format once between normal
    // attempts without another Pause, a new format or a later deadline.
    pub(crate) fn retry_format_on_poll(&mut self, now: Instant) -> Option<Vec<u8>> {
        if !self.awaiting_format
            || !self.format_probe
            || now >= self.due
            || self.due.duration_since(now) > RETRY / 2
        {
            return None;
        }
        self.format_probe = false;
        Some(self.format_request())
    }

    pub fn tick(&mut self, now: Instant) -> io::Result<Option<Action>> {
        if !self.missing_volume && self.capture_due.is_some_and(|due| now >= due) {
            self.capture_due = None;
            self.microphone_stalled = true;
            eprintln!("Headset microphone stalled. No valid capture for 10 seconds.");
        }
        if self.started
            && let Some(desktop) = &mut self.desktop
        {
            // Read-only defaults describe hardware state. Only seed
            // PipeWire with gains we can actually transfer from a jack.
            let levels = if self.jack {
                self.mixer.desktop_levels()
            } else {
                [100; 2]
            };
            desktop.service(self.selected, levels, now);
            if self.missing_volume && desktop.streams() != (false, false) {
                // The streams opened at unity. A late report must leave
                // both their user volume and the device gain intact.
                self.setup_gain = false;
            }
            if self.setup_gain
                && desktop.ready()
                && self.mixer.mutes(now).is_some_and(|m| !m.pending)
            {
                let (mic, speaker) = desktop.streams();
                self.setup_gain = false;
                if let Some(request) = self.mixer.desktop_gain(mic, speaker, now) {
                    return Ok(Some(Action::Volume(request)));
                }
            }
        }
        if !self.started && now >= self.due {
            if self.running {
                if self.attempts >= 6 {
                    return Err(Error::other("no audio volume or capture after START"));
                }
                self.attempts += 1;
                self.due = now + Duration::from_millis(500);
                return Ok(Some(Action::Start));
            }
            if self.attempts >= 4 {
                return Err(Error::other("audio format negotiation timed out"));
            }
            self.attempts += 1;
            self.due = now + RETRY;
            self.awaiting_format = true;
            self.format_probe = true;
            return Ok(Some(Action::Configure(self.format_request())));
        }
        if self.render_deadline().is_none_or(|due| now < due) {
            return Ok(None);
        }
        self.next_render = if now.saturating_duration_since(self.next_render) >= INTERVAL {
            now + INTERVAL
        } else {
            self.next_render + INTERVAL
        };
        let mut data = vec![0; self.flow];
        let frame = Format::decode(self.selected[1]).unwrap().frame();
        // START keeps both directions clocked until STOP or unplug. When
        // PipeWire suspends its sink, the controller still needs each
        // negotiated period. Omitting it can take the whole pad offline.
        self.desktop
            .as_mut()
            .unwrap()
            .playback(&mut data, frame, now);
        Ok(Some(Action::Render(data)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negotiate_only_advertised_formats_with_a_bounded_retry() -> io::Result<()> {
        let now = Instant::now();
        assert!(Audio::new(&[0, 0, 17, 10], (0, 0), now).is_none());
        let mut audio = Audio::new(&[9, 16, 0, 5], (0, 0), now).unwrap();
        assert!(audio.control(&[2, 9, 16], now).is_none());
        assert!(matches!(audio.tick(now)?, Some(Action::Configure(v)) if v == [2, 9, 16]));
        assert!(audio.control(&[2, 1, 1], now).is_none());
        assert!(audio.tick(now)?.is_none());
        audio.control(&[2, 0, 5], now);
        assert!(audio.control(&[2, 0, 5], now).is_none());
        for n in 0..3 {
            assert!(matches!(
                audio.tick(now + RETRY * n)?,
                Some(Action::Configure(v)) if v == [2, 0, 5]
            ));
        }
        assert!(audio.tick(now + RETRY * 3).is_err());
        Ok(())
    }

    #[test]
    fn chat_headset_uses_its_mono_configuration_and_volume_report() -> io::Result<()> {
        let now = Instant::now();
        let mut audio = Audio::new(&[9, 9], (0x045e, 0x0111), now).unwrap();
        assert!(matches!(audio.tick(now)?, Some(Action::Configure(v)) if v == [1, 4]));
        assert!(audio.control(&[2, 9, 9], now).is_none());
        assert!(matches!(audio.control(&[1, 4], now), Some(Action::Start)));
        audio.control(&[0, 5, 0, 64, 80], now);
        assert!(audio.started);
        assert!(
            audio
                .mixer
                .info()
                .unwrap()
                .contains("speaker=64 (read-only)")
        );
        assert!(audio.mixer_request("microphone", "10", now).is_err());
        let mut fallback = Audio::new(&[9, 9, 5, 5], (0x045e, 0x0111), now).unwrap();
        fallback.tick(now)?;
        fallback.control(&[1, 5], now);
        assert!(matches!(fallback.tick(now)?, Some(Action::Configure(v)) if v == [1, 5]));
        assert!(matches!(
            fallback.control(&[1, 5], now),
            Some(Action::Start)
        ));
        Ok(())
    }

    #[test]
    fn headset_desktop_manages_only_writable_jack_gains_once() -> io::Result<()> {
        use nix::{fcntl::OFlag, unistd::pipe2};

        for (product, speaker, mic, expected) in [
            (0x02f6, 198, 168, Some([100, 100])),
            (0x02f6, 70, 168, Some([70, 100])),
            (0x02f6, 198, 40, Some([100, 40])),
            (0x02f6, 128, 228, None),
            (0x02f6, 70, 40, None),
            (0x0b17, 198, 168, None),
        ] {
            let now = Instant::now();
            let mut audio = Audio::new(&[9, 16], (0x045e, product), now).unwrap();
            audio.tick(now)?;
            audio.control(&[2, 9, 16], now);
            audio.control(&[3, 135, speaker, 173, mic, 162, 0, 0], now);
            if speaker == 198 && mic == 168 {
                assert_eq!(audio.mixer.desktop_levels(), [40, 70]);
            }
            audio.attach("test".into(), "Test headset", 1, now);
            let (_reader, capture) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)?;
            let (playback, _writer) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)?;
            audio.attach_test_pipes(Some(capture.into()), Some(playback.into()), now);
            assert!(matches!(audio.tick(now)?, Some(Action::Render(_))));
            let action = audio.tick(now + RETRY)?;
            if let Some([out, input]) = expected {
                let Some(Action::Volume(request)) = action else {
                    panic!("missing jack levels")
                };
                assert_eq!(request, [3, 7, out, 45, input, 34, 0, 0]);
            } else {
                assert!(matches!(action, Some(Action::Render(_))));
            }
            audio.control(&[3, 135, 190, 173, 154, 162, 0, 0], now + RETRY);
            assert!(matches!(
                audio.tick(now + RETRY * 2)?,
                Some(Action::Render(_))
            ));
        }
        Ok(())
    }

    #[test]
    fn suspended_stereo_sink_keeps_the_negotiated_stream_until_audio_resumes() -> io::Result<()> {
        use nix::{fcntl::OFlag, unistd::pipe2};
        use std::{fs::File, io::Write};

        let now = Instant::now();
        let mut audio = Audio::new(&[9, 16], (0x045e, 0x02f6), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 9, 16], now);
        let (read, write) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)?;
        let mut speaker = File::from(write);
        audio.attach_test_pipes(None, Some(read.into()), now);
        let mut capture = [0; 382];
        capture[..2].copy_from_slice(&1536u16.to_le_bytes());
        // Simulate an idle desktop beyond the observed disconnect window.
        for i in 0..4000 {
            let at = now + INTERVAL * i;
            audio.capture(&capture, at);
            assert!(matches!(audio.tick(at)?, Some(Action::Render(v)) if v == [0; 1536]));
            assert!(audio.tick(at)?.is_none());
        }
        let stereo = [1, 2, 3, 4].repeat(384);
        speaker.write_all(&stereo)?;
        assert!(
            matches!(audio.tick(now + INTERVAL * 4000)?, Some(Action::Render(v)) if v == stereo)
        );
        Ok(())
    }

    #[test]
    fn short_wireless_periods_keep_the_negotiated_sample_rates() -> io::Result<()> {
        use nix::{fcntl::OFlag, unistd::pipe2};
        use std::{
            fs::File,
            io::{Read, Write},
        };

        let now = Instant::now();
        let mut audio = Audio::new(&[9, 16, 9, 9], (0x045e, 0x02f6), now).unwrap();
        assert!(matches!(audio.tick(now)?, Some(Action::Configure(v)) if v == [2, 9, 16]));
        assert!(matches!(
            audio.control(&[2, 9, 16], now),
            Some(Action::Start)
        ));
        let (capture_read, capture_write) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)?;
        let (render_read, render_write) = pipe2(OFlag::O_NONBLOCK | OFlag::O_CLOEXEC)?;
        let mut microphone = File::from(capture_read);
        let mut headphones = File::from(render_write);
        audio.attach_test_pipes(Some(capture_write.into()), Some(render_read.into()), now);

        // Short mic packets can request a full period or a clock correction.
        for (i, (frames, requested)) in [(190, 384), (190, 383), (192, 384), (190, 385)]
            .into_iter()
            .enumerate()
        {
            let at = now + INTERVAL * i as u32;
            let pcm = vec![i as u8 + 1; frames * 2];
            let speaker = vec![i as u8 + 5; requested * 4];
            let mut packet = (speaker.len() as u16).to_le_bytes().to_vec();
            packet.extend_from_slice(&pcm);
            headphones.write_all(&speaker)?;
            audio.capture(&packet, at);
            let mut captured = [0; 400];
            let n = microphone.read(&mut captured)?;
            assert_eq!(&captured[..n], pcm);
            assert!(matches!(audio.tick(at)?, Some(Action::Render(v)) if v == speaker));
            assert!(audio.tick(at + Duration::from_millis(1))?.is_none());
        }
        // Truncation and partial samples must not clock the headset.
        for len in [0, 2, 378, 379, 381, 400] {
            let mut packet = 1536u16.to_le_bytes().to_vec();
            packet.resize(2 + len, 0);
            audio.capture(&packet, now + INTERVAL * 4);
            assert_eq!(audio.flow, 1540);
            assert_eq!(
                microphone.read(&mut [0; 1]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
        for request in [0u16, 1, 1520, 1535, 1544, u16::MAX] {
            let mut packet = request.to_le_bytes().to_vec();
            packet.resize(382, 1);
            audio.capture(&packet, now + INTERVAL * 4);
            assert_eq!(audio.flow, 1540);
        }
        Ok(())
    }

    #[test]
    fn microphone_stall_requires_capture_and_recovers_without_restarting() -> io::Result<()> {
        let now = Instant::now();
        let volume = [3, 0, 50, 50, 100, 0, 0, 0];
        let mut audio = Audio::new(&[5, 0], (0, 0), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 5, 0], now);
        audio.control(&volume, now);
        let deadline = now + CAPTURE_TIMEOUT;
        audio.control(&volume, deadline - INTERVAL);
        audio.capture(&[0; 7], deadline - INTERVAL);
        audio.tick(deadline - INTERVAL)?;
        assert!(!audio.status().microphone_stalled);
        assert!(audio.tick(deadline)?.is_none());
        assert!(audio.status().microphone_stalled);
        audio.control(&volume, deadline);
        assert!(audio.status().microphone_stalled);
        audio.capture(&[0; 258], deadline);
        assert!(!audio.status().microphone_stalled);
        audio.tick(deadline + CAPTURE_TIMEOUT)?;
        assert!(audio.status().microphone_stalled);

        let mut speaker = Audio::new(&[0, 5], (0, 0), now).unwrap();
        speaker.tick(now)?;
        speaker.control(&[2, 0, 5], now);
        speaker.control(&volume, now);
        speaker.tick(deadline)?;
        assert!(!speaker.status().microphone_stalled);
        Ok(())
    }

    #[test]
    fn capture_before_volume_leaves_mixer_unknown() -> io::Result<()> {
        let now = Instant::now();
        let mut audio = Audio::new(&[5, 5], (0, 0), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 5, 5], now);
        audio.attach_test_pipes(None, None, now);
        audio.capture(&[0; 258], now);
        assert!(matches!(audio.tick(now)?, Some(Action::Render(v)) if v == [0; 256]));
        assert_eq!(audio.render_deadline(), Some(now + INTERVAL));
        let waiting = "waiting for the headset volume report";
        assert_eq!(audio.mixer.info(), Err(waiting));
        assert!(audio.status().missing_volume);
        assert!(
            audio
                .mixer_info()
                .unwrap()
                .contains("speaker=50 balance=50 microphone=100")
        );
        assert_eq!(audio.mixer.desktop_levels(), [100, 100]);
        assert_eq!(audio.mixer_request("speaker", "30", now), Err(waiting));
        audio.control(&[3, 5, 128 | 64, 100, 80, 0, 0, 0], now);
        assert!(!audio.status().missing_volume);
        audio.capture(&[0; 258], now);
        let report = audio.mixer.info().unwrap();
        assert!(report.contains("speaker=64 (writable)"));
        assert!(report.contains("microphone-mute=1"));
        assert!(audio.mixer_request("microphone", "10", now).is_err());
        assert_eq!(audio.mixer_request("speaker", "30", now).unwrap()[2], 30);
        Ok(())
    }

    #[test]
    fn late_volume_does_not_change_gain_on_an_existing_stream() -> io::Result<()> {
        for product in [0x0b17, 0x02f6] {
            let now = Instant::now();
            let mut audio = Audio::new(&[5, 5], (0x045e, product), now).unwrap();
            audio.tick(now)?;
            audio.control(&[2, 5, 5], now);
            audio.attach("test".into(), "Test headset", 1, now);
            audio.attach_test_pipes(None, Some(std::fs::File::open("/dev/zero")?), now);
            audio.capture(&[0; 258], now);
            assert!(matches!(audio.tick(now)?, Some(Action::Render(_))));
            assert!(!audio.setup_gain);
            assert_eq!(audio.mixer.desktop_levels(), [100; 2]);
            assert!(audio.mixer_info().unwrap().contains("speaker=50"));
            audio.control(&[3, 0, 128 | 64, 100, 80, 0, 0, 0], now + INTERVAL);
            assert!(!audio.missing_volume);
            assert!(matches!(audio.tick(now + RETRY)?, Some(Action::Render(_))));
            assert!(audio.mixer.info().unwrap().contains("speaker=64"));
        }
        Ok(())
    }

    #[test]
    fn one_way_audio_and_desktop_disconnect() -> io::Result<()> {
        use nix::{
            fcntl::{FcntlArg, OFlag, fcntl},
            unistd::pipe2,
        };
        use std::{
            fs::File,
            io::{Read, Write},
        };

        let now = Instant::now();
        let mut mic = Audio::new(&[5, 0], (0, 0), now).unwrap();
        mic.tick(now)?;
        mic.control(&[2, 5, 0], now);
        // Other tests spawn helpers in parallel. An inherited writer
        // would hide EOF from the nonblocking playback reader.
        let (r, w) = pipe2(OFlag::O_CLOEXEC)?;
        crate::set_nonblocking(&w)?;
        crate::set_nonblocking(&r)?;
        mic.attach_test_pipes(Some(w.into()), None, now);
        let mut input = vec![0; 2];
        input.extend_from_slice(&[72; 256]);
        mic.capture(&input, now);
        assert!(mic.status().microphone && !mic.status().playback);
        let mut received = [0; 256];
        File::from(r).read_exact(&mut received)?;
        assert_eq!(received, [72; 256]);
        assert!(mic.tick(now)?.is_none());
        assert!(mic.render_deadline().is_none());

        let mut speaker = Audio::new(&[0, 5], (0, 0), now).unwrap();
        speaker.tick(now)?;
        speaker.control(&[2, 0, 5], now);
        let (r, w) = pipe2(OFlag::O_CLOEXEC)?;
        crate::set_nonblocking(&r)?;
        let mut writer = File::from(w);
        let flags = fcntl(&r, FcntlArg::F_GETFL)?;
        assert!(OFlag::from_bits_retain(flags).contains(OFlag::O_NONBLOCK));
        speaker.attach_test_pipes(None, Some(r.into()), now);
        speaker.capture(&254u16.to_le_bytes(), now);
        writer.write_all(&[12; 254])?;
        assert!(matches!(speaker.tick(now)?, Some(Action::Render(v)) if v == [12;254]));
        assert!(speaker.status().playback && !speaker.status().microphone);
        assert!(matches!(speaker.tick(now + INTERVAL)?, Some(Action::Render(v)) if v == [0;254]));
        assert!(speaker.status().playback);
        writer.write_all(&[0; 254])?;
        assert!(matches!(speaker.tick(now+INTERVAL*2)?, Some(Action::Render(v)) if v == [0;254]));
        drop(writer);
        assert!(
            matches!(speaker.tick(now + INTERVAL * 3)?, Some(Action::Render(v)) if v == [0;254])
        );
        assert!(!speaker.status().playback);
        assert!(
            matches!(speaker.tick(now + INTERVAL * 4)?, Some(Action::Render(v)) if v == [0;254])
        );
        Ok(())
    }
}
