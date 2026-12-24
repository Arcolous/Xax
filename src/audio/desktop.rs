use super::{Format, RETRY};
use nix::{
    fcntl::OFlag,
    unistd::{Uid, User, fchown, pipe2},
};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, Error, ErrorKind, Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        process::CommandExt,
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
    let mut command = Command::new("pw-cli");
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
    ready: bool,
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
        profile: &str,
        levels: [u8; 2],
    ) -> io::Result<Self> {
        let mut streams = Self::default();
        for (index, code) in formats.into_iter().enumerate() {
            let Some(format) = Format::decode(code) else {
                continue;
            };
            // The synchronous PipeWire module consumes each graph buffer once.
            // An asynchronous recording stream used as a sink can skip and
            // repeat buffers when an effects graph relinks to it.
            let (read, write) = pipe2(OFlag::O_CLOEXEC | OFlag::O_NONBLOCK)?;
            let (mode, class, label, local, peer) = if index == 0 {
                ("source", "Source", "Microphone", write, read)
            } else {
                ("sink", "Sink", "Headphones", read, write)
            };
            // The module reopens the inherited anonymous pipe read/write.
            // Give the desktop account access before dropping privileges.
            if let Some(user) = account {
                fchown(&peer, Some(user.uid), None)?;
            }
            let position = if format.channels == 1 {
                "MONO"
            } else {
                "FL FR"
            };
            let description = serde_json::to_string(&format!("{model} {label}"))?;
            let rate = format.rate;
            let frames = format.period() / format.frame();
            // WirePlumber restores volume by application ID and media class.
            // Its initial volume is linear, while desktop percentages are cubic.
            let volume = (f64::from(levels[index]) / 100.).powi(3);
            let options = format!(
                "{{ tunnel.mode = {mode} pipe.filename = /proc/self/fd/0 \
                audio.format = S16LE audio.rate = {rate} audio.channels = {} \
                audio.position = [ {position} ] stream.props = {{ \
                node.name = xax.{address}.{class} node.description = {description} \
                application.id = org.xax.headset.{profile} state.default-volume = {volume} \
                node.latency = {frames}/{rate} device.form-factor = headset \
                node.virtual = false priority.session = 0 }} }}",
                format.channels
            );
            // pw-cli owns the module. Killing the child removes just this
            // endpoint, with no server configuration or named FIFO to undo.
            let child = Process(
                command(account)
                    .args([
                        "--monitor",
                        "load-module",
                        "libpipewire-module-pipe-tunnel",
                        &options,
                    ])
                    .stdin(peer)
                    .stdout(Stdio::null())
                    // Monitoring can report unrelated disappearing graph
                    // objects. Report the helper's own exit in service().
                    .stderr(Stdio::null())
                    .spawn()?,
            );
            if index == 0 {
                streams.capture = Some(local.into());
            } else {
                streams.playback = Some(local.into());
            }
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
    profile: String,
    streams: Option<Streams>,
    next_check: Instant,
}

impl Desktop {
    pub(super) fn new(address: String, model: &str, profile: String, now: Instant) -> Self {
        let routing = Routing::resolve(Uid::effective().is_root(), |key| env::var_os(key))
            .inspect_err(|e| eprintln!("{address}: {e}"))
            .ok();
        Self {
            routing,
            address,
            model: model.to_owned(),
            profile,
            streams: None,
            next_check: now,
        }
    }

    pub(super) fn streams(&self) -> (bool, bool) {
        self.streams.as_ref().map_or((false, false), |s| {
            (s.capture.is_some(), s.playback.is_some())
        })
    }

    pub(super) fn ready(&self) -> bool {
        self.streams.as_ref().is_some_and(|s| s.ready)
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

    pub(super) fn service(&mut self, formats: [u8; 2], levels: [u8; 2], now: Instant) {
        if now < self.next_check {
            return;
        }
        self.next_check = now + RETRY;
        self.update_seat(crate::logind::active_user);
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
            // Wait for a successful health check before changing jack gain.
            streams.ready = true;
            return;
        }
        if self.streams.take().is_some() {
            eprintln!(
                "{}: PipeWire headset helper exited, reopening audio",
                self.address
            );
        }
        if let Some(user) = account
            && !fs::symlink_metadata(format!("/run/user/{}/pipewire-0", user.uid))
                .is_ok_and(|m| m.file_type().is_socket() && m.uid() == user.uid.as_raw())
        {
            return;
        }
        match Streams::open(
            account,
            formats,
            &self.address,
            &self.model,
            &self.profile,
            levels,
        ) {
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
        let mut desktop = Self::new("test".into(), "Test headset", "test".into(), now);
        desktop.routing = Some(Routing::Current);
        desktop.next_check = now + RETRY;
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
    use crate::audio::{Action, Audio};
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
        let mut desktop =
            Desktop::new("test".into(), "Test headset", "test".into(), Instant::now());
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
    #[ignore = "requires pw-cli, pw-dump and a PipeWire server"]
    fn linux_headset_jack_publishes_synchronous_nodes_with_separate_levels() -> io::Result<()> {
        let now = Instant::now();
        let address = format!("jack-test-{}", std::process::id());
        let mut audio = Audio::new(&[9, 16], (0x045e, 0x02f6), now).unwrap();
        audio.tick(now)?;
        audio.control(&[2, 9, 16], now);
        audio.attach(address.clone(), "Test jack", 42, now);
        audio.control(&[3, 132, 128 + 70, 178, 128 + 40, 178, 0, 0], now);
        audio.tick(now)?;

        // Check the published graph, including the scheduling property that
        // caused repeated buffers after an effects processor relinked.
        for _ in 0..50 {
            let graph: Vec<serde_json::Value> =
                serde_json::from_slice(&Command::new("pw-dump").output()?.stdout)?;
            let mut profile = None;
            for (class, rate, channels, volume) in
                [("Source", 24000, 1, 0.064), ("Sink", 48000, 2, 0.343)]
            {
                let name = format!("xax.{address}.{class}");
                let Some(props) = graph
                    .iter()
                    .map(|node| &node["info"]["props"])
                    .find(|props| props["node.name"] == name)
                else {
                    break;
                };
                assert_ne!(props["node.async"], true);
                assert_eq!(props["node.virtual"], false);
                assert_eq!(props["media.class"], format!("Audio/{class}"));
                assert_eq!(props["audio.rate"], rate);
                assert_eq!(props["audio.channels"], channels);
                let level = props["state.default-volume"].as_f64().unwrap();
                assert!((level - volume).abs() < 1e-6);
                let id = props["application.id"].as_str().unwrap();
                assert!(id.starts_with("org.xax.headset."));
                if let Some(microphone) = profile {
                    assert_eq!(id, microphone);
                    return Ok(());
                }
                profile = Some(id);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err(Error::other("missing headset source or sink"))
    }

    #[test]
    #[ignore = "requires pw-cli, pw-link and a PipeWire server"]
    fn linux_headset_pcm_round_trip() -> io::Result<()> {
        for (capture, render) in [(9, 9), (16, 16), (9, 16)] {
            let now = Instant::now();
            let address = format!("test-{}-{capture}-{render}", std::process::id());
            let mut audio = Audio::new(&[capture, render], (0, 0), now).unwrap();
            audio.tick(now)?;
            assert!(matches!(
                audio.control(&[2, capture, render], now),
                Some(Action::Start)
            ));
            audio.attach(address.clone(), "Test headset", 1, now);
            audio.control(&[3, 4, 100, 50, 100, 0, 0, 0], now);
            audio.tick(now)?;
            loopback(&mut audio, &address)?;

            // Lose a pw-cli child while the headset stays connected. The next
            // desktop health check must publish fresh ports for the same endpoint.
            let desktop = audio.desktop.as_mut().unwrap();
            let child = &mut desktop.streams.as_mut().unwrap().processes[0].0;
            child.kill()?;
            child.wait()?;
            std::thread::sleep(RETRY);
            audio.tick(Instant::now())?;
            loopback(&mut audio, &address)?;
        }
        Ok(())
    }

    fn loopback(audio: &mut Audio, address: &str) -> io::Result<()> {
        let source = format!("xax.{address}.Source");
        let sink = format!("xax.{address}.Sink");
        let [capture, render] = audio.selected.map(|code| Format::decode(code).unwrap());
        let channels = |format: Format| {
            if format.channels == 2 {
                &["FL", "FR"][..]
            } else {
                &["MONO"][..]
            }
        };
        // Connect only the two test nodes. Audio must cross the PipeWire graph
        // from the simulated headset microphone back to its simulated speaker.
        // The controller jack's mono mic is linked only to the left speaker.
        for (input, output) in channels(capture).iter().zip(channels(render)) {
            let src = format!("{source}:capture_{input}");
            let dst = format!("{sink}:playback_{output}");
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
        let period = render.period() as u16;
        let mut input = period.to_le_bytes().to_vec();
        let frames = if capture.rate != render.rate {
            190
        } else {
            capture.period() / capture.frame()
        };
        for n in 0..frames {
            let left = if n % 16 < 8 { 8192i16 } else { -8192i16 };
            input.extend(left.to_le_bytes());
            if capture.channels == 2 {
                input.extend((-left / 2).to_le_bytes());
            }
        }
        // Keep the jack streaming long enough to cross multiple graph
        // cycles and exercise its shorter capture packets at 24 kHz.
        let jack = capture.rate != render.rate;
        let mut needed = if jack { 50 } else { 1 };
        let mut next = Instant::now();
        let interval = Duration::from_secs_f64(frames as f64 / f64::from(capture.rate));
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
                for frame in values.chunks_exact(render.channels) {
                    if capture.channels == 2
                        && (2 * i32::from(frame[1]) + i32::from(frame[0])).abs() >= 128
                    {
                        continue;
                    }
                    if jack {
                        assert!(frame[1].unsigned_abs() < 128);
                    }
                    positive += usize::from(frame[0] > 2048);
                    negative += usize::from(frame[0] < -2048);
                }
                if positive >= 8 && negative >= 8 {
                    needed -= 1;
                    if needed == 0 {
                        return Ok(());
                    }
                }
            }
            next += interval;
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        Err(Error::other(
            "no microphone PCM reached the virtual headset speaker",
        ))
    }
}
