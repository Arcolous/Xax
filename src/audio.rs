//! GIP stereo/mono PCM over the wireless adapter's 8-ms audio queue.
mod desktop;
use desktop::Desktop;
use std::{
    io::{self, Error},
    time::{Duration, Instant},
};

pub(crate) const INTERVAL: Duration = Duration::from_millis(8);
const RETRY: Duration = Duration::from_secs(1);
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
    fn period(self) -> usize {
        self.rate as usize * self.channels * 2 * 8 / 1000
    }
}

pub enum Action {
    Configure(Vec<u8>),
    Start,
    Render(Vec<u8>),
}
pub struct Audio {
    pub mixer: crate::accessory::Mixer,
    formats: Vec<[u8; 2]>,
    selected: [u8; 2],
    chat: bool,
    awaiting_format: bool,
    attempts: u8,
    due: Instant,
    running: bool,
    started: bool,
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
            awaiting_format: false,
            attempts: 0,
            due: now,
            running: false,
            started: false,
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
            self.started = true;
        }
        None
    }

    pub fn mixer_request(
        &mut self,
        name: &str,
        value: &str,
        now: Instant,
    ) -> Result<[u8; 8], &'static str> {
        let stereo = Format::decode(self.selected[1]).is_some_and(|f| f.channels == 2);
        self.mixer.set(name, value, stereo, now)
    }
    pub fn attach(&mut self, address: String, model: &str, now: Instant) {
        self.desktop = Some(Desktop::new(address, model, now));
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
        if !self.running || samples.len() != capture.map_or(0, Format::period) {
            return;
        }
        if let Some(desktop) = &mut self.desktop
            && !samples.is_empty()
        {
            desktop.capture(samples, now);
        }
        if let Some(format) = render {
            let bytes = usize::from(u16::from_le_bytes(*rate));
            let frame = format.channels * 2;
            if bytes.abs_diff(format.period()) <= frame && bytes.is_multiple_of(frame) {
                self.flow = bytes;
            }
        }
        // Capture confirms START even if the volume report hasn't arrived.
        self.started = true;
    }

    pub fn status(&self) -> crate::status::Audio {
        let (microphone, playback) = self
            .desktop
            .as_ref()
            .map_or((false, false), Desktop::streams);
        crate::status::Audio {
            microphone: self.started && microphone,
            playback: self.started && playback,
        }
    }

    pub fn render_deadline(&self) -> Option<Instant> {
        (self.started && self.flow != 0 && self.desktop.is_some()).then_some(self.next_render)
    }

    pub fn tick(&mut self, now: Instant) -> io::Result<Option<Action>> {
        if self.running
            && let Some(desktop) = &mut self.desktop
        {
            desktop.service(self.selected, now);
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
            let [capture, render] = self.selected;
            self.awaiting_format = true;
            let request = if self.chat {
                vec![1, if capture == 9 { 4 } else { 5 }]
            } else {
                vec![2, capture, render]
            };
            return Ok(Some(Action::Configure(request)));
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
        let frame = Format::decode(self.selected[1]).unwrap().channels * 2;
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
    fn capture_before_volume_leaves_mixer_unknown() -> io::Result<()> {
        let now = Instant::now();
        let mut audio = Audio::new(&[5, 5], (0, 0), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 5, 5], now);
        audio.attach_test_pipes(None, None, now);
        audio.capture(&[0; 258], now);
        assert!(matches!(audio.tick(now)?, Some(Action::Render(_))));
        let waiting = "waiting for the headset volume report";
        assert_eq!(audio.mixer.info(), Err(waiting));
        assert_eq!(audio.mixer_request("speaker", "30", now), Err(waiting));
        audio.control(&[3, 5, 128 | 64, 100, 80, 0, 0, 0], now);
        audio.capture(&[0; 258], now);
        let report = audio.mixer.info().unwrap();
        assert!(report.contains("speaker=64 (writable)"));
        assert!(report.contains("microphone-mute=1"));
        assert!(audio.mixer_request("microphone", "10", now).is_err());
        assert_eq!(audio.mixer_request("speaker", "30", now).unwrap()[2], 30);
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
        drop(writer);
        assert!(matches!(speaker.tick(now+INTERVAL)?, Some(Action::Render(v)) if v == [0;254]));
        assert!(!speaker.status().playback);
        assert!(matches!(speaker.tick(now+INTERVAL*2)?, Some(Action::Render(v)) if v == [0;254]));
        Ok(())
    }
}
