use super::{Format, RETRY};
use nix::unistd::{Uid, User};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, Error, ErrorKind, Read, Write},
    os::{
        fd::OwnedFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            process::CommandExt,
        },
    },
    process::{Child, Command, Stdio},
    time::Instant,
};

#[derive(Debug, PartialEq, Eq)]
enum Routing {
    Current,
    Fixed(User),
    ActiveSeat(Option<User>),
}

fn desktop_user(uid: Uid) -> io::Result<User> {
    User::from_uid(uid)?.ok_or_else(|| Error::other(format!("unknown desktop user ID {uid}")))
}

impl Routing {
    fn resolve(root: bool, env: impl Fn(&str) -> Option<OsString>) -> io::Result<Self> {
        if !root {
            return Ok(Self::Current);
        }
        if let Some(uid) = env("XAX_AUDIO_UID").or_else(|| env("SUDO_UID")) {
            let uid = uid
                .to_str()
                .and_then(|id| id.parse::<u32>().ok())
                .filter(|&id| id != u32::MAX)
                .ok_or_else(|| Error::other("expected a numeric desktop user ID"))?;
            return Ok(Self::Fixed(desktop_user(Uid::from_raw(uid))?));
        }
        if ["XDG_RUNTIME_DIR", "PIPEWIRE_RUNTIME_DIR", "PIPEWIRE_REMOTE"]
            .iter()
            .any(|key| env(key).is_some())
        {
            return Ok(Self::Current);
        }
        Ok(Self::ActiveSeat(None))
    }
}

fn command(account: Option<&User>) -> Command {
    let mut command = Command::new("pw-cat");
    if let Some(user) = account {
        // CommandExt drops supplementary groups when setting the child UID.
        command
            .uid(user.uid.as_raw())
            .gid(user.gid.as_raw())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &user.dir)
            .env("XDG_RUNTIME_DIR", format!("/run/user/{}", user.uid));
    }
    command
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Default)]
struct Streams {
    capture: Option<File>,
    playback: Option<File>,
    processes: Vec<Process>,
    partial_frame: Vec<u8>,
}

impl Streams {
    fn open(
        account: Option<&User>,
        formats: [u8; 2],
        address: &str,
        model: &str,
    ) -> io::Result<Self> {
        let mut streams = Self::default();
        for (index, code) in formats.into_iter().enumerate() {
            let Some(format) = Format::decode(code) else {
                continue;
            };
            let capture = index == 0;
            let (direction, class) = if capture {
                ("--playback", "Source")
            } else {
                ("--record", "Sink")
            };
            let model = model.replace('\\', "\\\\").replace('"', "\\\"");
            let properties = format!(
                "{{ media.class = Audio/{class} node.name = xax.{address}.{class} node.description = \"{model} {address} {class}\" node.virtual = true priority.session = 0 }}"
            );
            let mut child = Process(
                command(account)
                    .args([
                        direction,
                        "--target=0",
                        "--latency=8ms",
                        "--raw",
                        "--format=s16",
                        &format!("--rate={}", format.rate),
                        &format!("--channels={}", format.channels),
                        &format!("--properties={properties}"),
                        "-",
                    ])
                    .stdin(if capture {
                        Stdio::piped()
                    } else {
                        Stdio::null()
                    })
                    .stdout(if capture {
                        Stdio::null()
                    } else {
                        Stdio::piped()
                    })
                    .spawn()?,
            );
            let (slot, fd) = if capture {
                (
                    &mut streams.capture,
                    OwnedFd::from(child.0.stdin.take().unwrap()),
                )
            } else {
                (
                    &mut streams.playback,
                    OwnedFd::from(child.0.stdout.take().unwrap()),
                )
            };
            crate::set_nonblocking(&fd)?;
            *slot = Some(fd.into());
            streams.processes.push(child);
        }
        Ok(streams)
    }

    fn capture(&mut self, samples: &[u8]) -> io::Result<()> {
        let Some(pipe) = &mut self.capture else {
            return Ok(());
        };
        // One period is at most 1536 bytes, below Linux PIPE_BUF. A full
        // nonblocking pipe drops one whole period without splitting a sample.
        loop {
            match pipe.write(samples) {
                Ok(n) if n == samples.len() => return Ok(()),
                Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Ok(_) => return Err(Error::other("short microphone pipe write")),
                Err(e) => return Err(e),
            }
        }
    }

    fn playback(&mut self, data: &mut [u8], frame: usize) -> io::Result<()> {
        let Some(pipe) = &mut self.playback else {
            return Ok(());
        };
        let mut n = self.partial_frame.len();
        data[..n].copy_from_slice(&self.partial_frame);
        self.partial_frame.clear();
        while n < data.len() {
            match pipe.read(&mut data[n..]) {
                Ok(0) => return Err(Error::other("headset playback stream closed")),
                Ok(count) => n += count,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let aligned = n - n % frame;
        self.partial_frame.extend_from_slice(&data[aligned..n]);
        data[aligned..].fill(0);
        Ok(())
    }
}

pub(super) struct Desktop {
    routing: Option<Routing>,
    address: String,
    model: String,
    streams: Option<Streams>,
    next_check: Instant,
}

impl Desktop {
    pub(super) fn new(address: String, model: &str, now: Instant) -> Self {
        let routing = Routing::resolve(Uid::effective().is_root(), |key| env::var_os(key))
            .inspect_err(|e| eprintln!("{address}: {e}"))
            .ok();
        Self {
            routing,
            address,
            model: model.to_owned(),
            streams: None,
            next_check: now,
        }
    }

    pub(super) fn streams(&self) -> (bool, bool) {
        self.streams.as_ref().map_or((false, false), |s| {
            (s.capture.is_some(), s.playback.is_some())
        })
    }

    fn update_seat(&mut self, active_user: impl FnOnce() -> Option<Uid>) {
        let Some(Routing::ActiveSeat(user)) = &mut self.routing else {
            return;
        };
        let uid = active_user();
        if user.as_ref().map(|u| u.uid) == uid {
            return;
        }
        // Drop both pipes before resolving the new account. The old user's
        // PipeWire server may still be running, even after logout.
        self.streams = None;
        *user = uid.and_then(|uid| {
            desktop_user(uid)
                .inspect_err(|e| eprintln!("{}: {e}", self.address))
                .ok()
        });
    }

    pub(super) fn service(&mut self, formats: [u8; 2], now: Instant) {
        if now < self.next_check {
            return;
        }
        self.next_check = now + RETRY;
        self.update_seat(super::logind::active_user);
        let account = match &self.routing {
            Some(Routing::Current) => None,
            Some(Routing::Fixed(user) | Routing::ActiveSeat(Some(user))) => Some(user),
            None | Some(Routing::ActiveSeat(None)) => return,
        };
        if let Some(streams) = &mut self.streams
            && streams
                .processes
                .iter_mut()
                .all(|p| matches!(p.0.try_wait(), Ok(None)))
        {
            return;
        }
        self.streams = None;
        if let Some(user) = account
            && !fs::symlink_metadata(format!("/run/user/{}/pipewire-0", user.uid))
                .is_ok_and(|m| m.file_type().is_socket() && m.uid() == user.uid.as_raw())
        {
            return;
        }
        match Streams::open(account, formats, &self.address, &self.model) {
            Ok(streams) => self.streams = Some(streams),
            Err(e) => eprintln!("{}: could not open headset audio: {e}", self.address),
        }
    }

    fn disconnected(&mut self, e: Error, now: Instant) {
        eprintln!("{}: desktop audio disconnected: {e}", self.address);
        self.streams = None;
        self.next_check = now + RETRY;
    }

    pub(super) fn capture(&mut self, samples: &[u8], now: Instant) {
        if let Some(streams) = &mut self.streams
            && let Err(e) = streams.capture(samples)
        {
            self.disconnected(e, now);
        }
    }

    pub(super) fn playback(&mut self, bytes: &mut [u8], frame: usize, now: Instant) {
        if let Some(streams) = &mut self.streams
            && let Err(e) = streams.playback(bytes, frame)
        {
            bytes.fill(0);
            self.disconnected(e, now);
        }
    }

    #[cfg(test)]
    pub(super) fn from_pipes(capture: Option<File>, playback: Option<File>, now: Instant) -> Self {
        let mut desktop = Self::new("test".into(), "Test headset", now);
        desktop.routing = Some(Routing::Current);
        desktop.streams = Some(Streams {
            capture,
            playback,
            ..Streams::default()
        });
        desktop
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Action, Audio, INTERVAL};
    use std::time::Duration;

    #[test]
    fn only_an_unconfigured_root_service_follows_the_seat() -> io::Result<()> {
        let configured = |key: &str| match key {
            "XAX_AUDIO_UID" => Some("0".into()),
            "SUDO_UID" => Some("invalid".into()),
            _ => None,
        };
        assert_eq!(Routing::resolve(false, configured)?, Routing::Current);
        let fixed = Routing::Fixed(desktop_user(Uid::from_raw(0))?);
        assert_eq!(Routing::resolve(true, configured)?, fixed);
        assert_eq!(
            Routing::resolve(true, |key| (key == "SUDO_UID").then(|| "0".into()))?,
            fixed
        );
        for name in ["XDG_RUNTIME_DIR", "PIPEWIRE_RUNTIME_DIR", "PIPEWIRE_REMOTE"] {
            assert_eq!(
                Routing::resolve(true, |key| (key == name).then(|| "custom".into()))?,
                Routing::Current
            );
        }
        assert_eq!(Routing::resolve(true, |_| None)?, Routing::ActiveSeat(None));
        Ok(())
    }

    #[test]
    fn invalid_override_never_selects_another_user() {
        for value in ["", "invalid", "-1", "4294967295", "4294967296"] {
            assert!(
                Routing::resolve(true, |key| match key {
                    "XAX_AUDIO_UID" => Some(value.into()),
                    "SUDO_UID" => Some("0".into()),
                    _ => None,
                })
                .is_err()
            );
        }
    }

    #[test]
    fn late_login_switch_and_logout_release_only_the_previous_streams() -> io::Result<()> {
        let mut desktop = Desktop::new("test".into(), "Test headset", Instant::now());
        desktop.routing = Some(Routing::ActiveSeat(None));
        desktop.update_seat(|| None);
        assert_eq!(desktop.routing, Some(Routing::ActiveSeat(None)));

        // Use a known local account for the lookup without opening real audio.
        let user = desktop_user(Uid::from_raw(0))?;
        desktop.update_seat(|| Some(user.uid));
        assert_eq!(
            desktop.routing,
            Some(Routing::ActiveSeat(Some(user.clone())))
        );
        desktop.streams = Some(Streams::default());
        desktop.update_seat(|| Some(user.uid));
        assert!(desktop.streams.is_some());

        let mut previous = user.clone();
        previous.uid = Uid::from_raw(1001);
        desktop.routing = Some(Routing::ActiveSeat(Some(previous)));
        desktop.update_seat(|| Some(user.uid));
        assert!(desktop.streams.is_none());
        assert_eq!(desktop.routing, Some(Routing::ActiveSeat(Some(user))));

        desktop.streams = Some(Streams::default());
        desktop.update_seat(|| None);
        assert!(desktop.streams.is_none());
        assert_eq!(desktop.routing, Some(Routing::ActiveSeat(None)));
        Ok(())
    }

    #[test]
    fn fixed_routing_never_queries_logind() -> io::Result<()> {
        let mut desktop = Desktop::from_pipes(None, None, Instant::now());
        for route in [
            Routing::Current,
            Routing::Fixed(desktop_user(Uid::from_raw(0))?),
        ] {
            desktop.routing = Some(route);
            desktop.update_seat(|| panic!("unexpected seat lookup"));
            assert!(desktop.streams.is_some());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires pw-cat, pw-link and a PipeWire server"]
    fn linux_headset_pcm_round_trip() -> io::Result<()> {
        for (format, channels) in [(9, &["MONO"][..]), (16, &["FL", "FR"][..])] {
            let now = Instant::now();
            let address = format!("test-{}-{format}", std::process::id());
            let mut audio = Audio::new(&[format, format], (0, 0), now).unwrap();
            audio.tick(now)?;
            assert!(matches!(
                audio.control(&[2, format, format], now),
                Some(Action::Start)
            ));
            audio.attach(address.clone(), "Test headset", now);
            audio.tick(now)?;
            loopback(&mut audio, &address, channels)?;

            // Lose a pw-cat child while the headset stays connected. The next
            // desktop health check must publish fresh ports for the same endpoint.
            let desktop = audio.desktop.as_mut().unwrap();
            let child = &mut desktop.streams.as_mut().unwrap().processes[0].0;
            child.kill()?;
            child.wait()?;
            std::thread::sleep(RETRY);
            audio.tick(Instant::now())?;
            loopback(&mut audio, &address, channels)?;
        }
        Ok(())
    }

    fn loopback(audio: &mut Audio, address: &str, channels: &[&str]) -> io::Result<()> {
        let source = format!("xax.{address}.Source");
        let sink = format!("xax.{address}.Sink");
        // Connect only the two test nodes. Audio must cross the PipeWire graph
        // from the simulated headset microphone back to its simulated speaker.
        for channel in channels {
            let src = format!("{source}:capture_{channel}");
            let dst = format!("{sink}:playback_{channel}");
            let mut linked = false;
            for _ in 0..100 {
                if Command::new("pw-link")
                    .args([&src, &dst])
                    .stderr(Stdio::null())
                    .status()?
                    .success()
                {
                    linked = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(linked, "missing virtual headset link {src} to {dst}");
        }
        let stereo = channels.len() == 2;
        let period: u16 = if stereo { 1536 } else { 384 };
        let mut input = period.to_le_bytes().to_vec();
        for n in 0..if stereo { 384 } else { 192 } {
            let left = if n % 16 < 8 { 8192i16 } else { -8192i16 };
            input.extend(left.to_le_bytes());
            if stereo {
                input.extend((-left / 2).to_le_bytes());
            }
        }
        for _ in 0..200 {
            audio.capture(&input, Instant::now());
            if let Some(Action::Render(bytes)) = audio.tick(Instant::now())? {
                assert_eq!(bytes.len(), usize::from(period));
                let values: Vec<_> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(i16::from_le_bytes)
                    .collect();
                // Opposite phase and unequal amplitudes detect swapped or
                // duplicated stereo channels. Allow for resampling in the graph.
                let mut positive = 0;
                let mut negative = 0;
                for frame in values.chunks_exact(channels.len()) {
                    if stereo && (2 * i32::from(frame[1]) + i32::from(frame[0])).abs() >= 128 {
                        continue;
                    }
                    positive += usize::from(frame[0] > 2048);
                    negative += usize::from(frame[0] < -2048);
                }
                if positive >= 8 && negative >= 8 {
                    return Ok(());
                }
            }
            std::thread::sleep(INTERVAL);
        }
        Err(Error::other(
            "no microphone PCM reached the virtual headset speaker",
        ))
    }
}
