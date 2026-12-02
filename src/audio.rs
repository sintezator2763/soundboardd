use crate::library::{Clip, FRAME_BYTES, RATE, Result, Settings, WAV_HEADER};
use libpulse_binding as pulse;
use pulse::callbacks::ListResult;
use pulse::context::{Context, FlagSet as ContextFlags, State as ContextState};
use pulse::def::BufferAttr;
use pulse::mainloop::standard::{IterateResult, Mainloop};
use pulse::proplist::Proplist;
use pulse::sample::{Format, Spec};
use pulse::stream::{FlagSet, PeekResult, SeekMode, State as StreamState, Stream};
use pulse::volume::{ChannelVolumes, Volume};
use std::cell::{Cell, LazyCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const BUS: &str = "soundboardd_mix";
const MIC: &str = "soundboardd_microphone";
const SESSION_PROPERTIES: &str =
    "priority.session=0 state.restore-props=false state.restore-target=false";
const BLOCK: usize = 1_024;
const MAX_BLOCKS_PER_TICK: usize = 10;
const FILE_FRAME_SIZE: usize = FRAME_BYTES as usize;
const FRAME_SIZE: usize = 2 * size_of::<f32>();
const VOICE_TARGET: usize = (RATE / 20) as usize;
const VOICE_LIMIT: usize = VOICE_TARGET * 4;
const VOICE_FADE: usize = (RATE / 500) as usize;
const PREVIEW_BACKLOG: usize = RATE as usize * FRAME_SIZE / 4;
const MAX_VOICES: usize = 24;
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(3);
const VOICE_RETRY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub struct Device {
    pub name: String,
    pub label: String,
}

#[derive(Default, Debug)]
pub struct Devices {
    pub inputs: Vec<Device>,
    pub outputs: Vec<Device>,
    pub default_input: String,
    pub default_output: String,
}

#[derive(Clone, Debug)]
pub struct Recorder {
    pub id: u32,
    pub client: u32,
    source: u32,
    pub name: String,
    pub input_name: String,
    pub connected: bool,
    pub muted: bool,
    pub running: bool,
}

#[derive(Default, Debug)]
pub struct Capture {
    pub recorders: Vec<Recorder>,
    pub input_muted: bool,
}

pub enum Command {
    Devices,
    Settings(Settings),
    Microphone(bool),
    MoveRecorder(u32, u32),
    Trigger(Clip, PathBuf, bool),
    Update(Clip),
    Seek(String, u64),
    Stop(Option<String>),
    Quit,
}

pub enum Event {
    Devices(Devices),
    Route { active: bool, voice: bool },
    Capture(Capture),
    Error(String),
}

#[derive(Clone)]
pub struct Triggers {
    clips: Arc<RwLock<HashMap<String, Clip>>>,
    root: PathBuf,
    tx: Sender<Command>,
}

impl Triggers {
    pub fn new(audio: &Audio, root: &Path, clips: &[Clip]) -> Self {
        let catalog = Self {
            clips: Arc::default(),
            root: root.into(),
            tx: audio.tx.clone(),
        };
        for clip in clips {
            catalog.upsert(clip);
        }
        catalog
    }

    pub fn upsert(&self, clip: &Clip) {
        let mut playable = clip.clone();
        playable.peaks = Vec::new();
        self.clips
            .write()
            .unwrap()
            .insert(clip.id.clone(), playable);
    }

    pub fn remove(&self, id: &str) {
        self.clips.write().unwrap().remove(id);
    }

    pub fn play(&self, id: &str) {
        if let Some(clip) = self.clips.read().unwrap().get(id).cloned() {
            let path = clip.path(&self.root);
            let _ = self.tx.send(Command::Trigger(clip, path, false));
        }
    }

    pub fn stop(&self) {
        let _ = self.tx.send(Command::Stop(None));
    }

    pub fn microphone(&self, active: bool) {
        let _ = self.tx.send(Command::Microphone(active));
    }
}

type Positions = Arc<RwLock<HashMap<String, (u64, bool)>>>;

pub struct Audio {
    tx: Sender<Command>,
    pub rx: Receiver<Event>,
    pub positions: Positions,
    capture_requests: SyncSender<()>,
}

pub struct AudioRuntime {
    thread: Option<JoinHandle<()>>,
    probe: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn new(settings: Settings) -> (Self, AudioRuntime) {
        let (tx, rx) = mpsc::channel();
        let (events, received) = mpsc::channel();
        let (capture_requests, requests) = mpsc::sync_channel(1);
        let probe_events = events.clone();
        let probe = thread::spawn(move || probe_capture(requests, probe_events));
        let positions = Positions::default();
        let engine_positions = positions.clone();
        let thread = thread::spawn(move || Engine::new(settings, events, engine_positions).run(rx));
        (
            Self {
                tx,
                rx: received,
                positions,
                capture_requests,
            },
            AudioRuntime {
                thread: Some(thread),
                probe: Some(probe),
            },
        )
    }

    pub fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }

    pub fn refresh_capture(&self) {
        let _ = self.capture_requests.try_send(());
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.send(Command::Quit);
    }
}

impl Drop for AudioRuntime {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(probe) = self.probe.take() {
            let _ = probe.join();
        }
    }
}

fn probe_capture(requests: Receiver<()>, events: Sender<Event>) {
    let mut connection: Option<Connection> = None;
    while requests.recv().is_ok() {
        let capture = (|| {
            if connection.is_none() {
                connection = Some(Connection::open()?);
            }
            let connection = connection.as_mut().unwrap();
            connection.pump()?;
            connection.capture()
        })();
        match capture {
            Ok(capture) => {
                let _ = events.send(Event::Capture(capture));
            }
            Err(_) => {
                connection = None;
                let _ = events.send(Event::Capture(Capture::default()));
            }
        }
    }
}

struct Connection {
    context: Context,
    mainloop: Mainloop,
    _cookie: Option<File>,
}

thread_local! {
    static AUDIO_READ_ONLY: LazyCell<bool> = LazyCell::new(restrict_audio_file_creation);
}

fn restrict_audio_file_creation() -> bool {
    const MAKE_DIR: u64 = 1 << 7;
    const MAKE_REG: u64 = 1 << 8;
    let rights = MAKE_DIR | MAKE_REG;
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &rights,
            size_of::<u64>(),
            0u32,
        )
    };
    if fd < 0 {
        return false;
    }
    let rules = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
    unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
            && libc::syscall(libc::SYS_landlock_restrict_self, rules.as_raw_fd(), 0u32) == 0
    }
}

fn anonymous_pulse_cookie(context: &mut Context) -> Result<Option<File>> {
    if AUDIO_READ_ONLY.with(|restricted| **restricted) {
        return Ok(None);
    }

    let home = std::env::var_os("HOME").map(PathBuf::from);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".config")));
    let existing = std::env::var_os("PULSE_COOKIE")
        .map(PathBuf::from)
        .into_iter()
        .chain(config.map(|path| path.join("pulse/cookie")))
        .chain(home.map(|path| path.join(".pulse-cookie")));
    if existing.into_iter().any(|path| path.is_file()) {
        return Ok(None);
    }
    let cookie = (|| -> std::io::Result<File> {
        let fd = unsafe { libc::memfd_create(c"soundboardd-pulse".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut cookie = unsafe { File::from_raw_fd(fd) };
        let mut bytes = [0; 256];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        cookie.write_all(&bytes)?;
        Ok(cookie)
    })()
    .map_err(|error| error.to_string())?;
    context
        .load_cookie_from_file(&format!("/proc/self/fd/{}", cookie.as_raw_fd()))
        .map_err(|error| format!("{error}"))?;
    Ok(Some(cookie))
}

impl Connection {
    fn open() -> Result<Self> {
        let mainloop = Mainloop::new().ok_or("PulseAudio: не удалось создать цикл событий")?;
        let mut context = Context::new(&mainloop, "soundboardd")
            .ok_or("PulseAudio: не удалось создать клиент")?;
        let cookie = anonymous_pulse_cookie(&mut context)?;
        context
            .connect(None, ContextFlags::NOAUTOSPAWN, None)
            .map_err(|e| format!("{e}"))?;
        let mut connection = Self {
            context,
            mainloop,
            _cookie: cookie,
        };
        let deadline = Instant::now() + CONNECTION_TIMEOUT;
        loop {
            connection.pump()?;
            if connection.context.get_state() == ContextState::Ready {
                return Ok(connection);
            }
            if Instant::now() >= deadline {
                return Err("Аудиосервер не ответил".into());
            }
            thread::sleep(Duration::from_millis(4));
        }
    }

    fn pump(&mut self) -> Result<()> {
        if matches!(
            self.mainloop.iterate(false),
            IterateResult::Err(_) | IterateResult::Quit(_)
        ) {
            return Err("Соединение с аудиосервером прервано".into());
        }
        if matches!(
            self.context.get_state(),
            ContextState::Failed | ContextState::Terminated
        ) {
            return Err(format!("PipeWire/PulseAudio: {}", self.context.errno()));
        }
        Ok(())
    }

    fn wait<T: ?Sized>(&mut self, mut op: pulse::operation::Operation<T>) -> Result<()> {
        use pulse::operation::State;
        let deadline = Instant::now() + CONNECTION_TIMEOUT;
        while op.get_state() == State::Running {
            if Instant::now() >= deadline {
                op.cancel();
                return Err("Аудиосервер не ответил".into());
            }
            if let Err(error) = self.pump() {
                op.cancel();
                return Err(error);
            }
            if op.get_state() == State::Running {
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    }

    fn is_pipewire(&mut self) -> Result<bool> {
        let detected = Rc::new(Cell::new(false));
        let result = detected.clone();
        let op = self.context.introspect().get_server_info(move |info| {
            result.set(
                info.server_name
                    .as_deref()
                    .is_some_and(|name| name.contains("PipeWire")),
            );
        });
        self.wait(op)?;
        Ok(detected.get())
    }

    fn devices(&mut self) -> Result<Devices> {
        let devices = Rc::new(RefCell::new(Devices::default()));
        let target = devices.clone();
        let op = self.context.introspect().get_server_info(move |info| {
            let mut devices = target.borrow_mut();
            devices.default_input = info.default_source_name.as_deref().unwrap_or("").into();
            devices.default_output = info.default_sink_name.as_deref().unwrap_or("").into();
        });
        self.wait(op)?;

        let target = devices.clone();
        let op = self.context.introspect().get_source_info_list(move |item| {
            if let ListResult::Item(info) = item
                && info.monitor_of_sink.is_none()
                && let Some(name) = info.name.as_deref()
                && name != MIC
            {
                target.borrow_mut().inputs.push(Device {
                    name: name.into(),
                    label: info.description.as_deref().unwrap_or(name).into(),
                });
            }
        });
        self.wait(op)?;

        let target = devices.clone();
        let op = self.context.introspect().get_sink_info_list(move |item| {
            if let ListResult::Item(info) = item
                && let Some(name) = info.name.as_deref()
                && name != BUS
            {
                target.borrow_mut().outputs.push(Device {
                    name: name.into(),
                    label: info.description.as_deref().unwrap_or(name).into(),
                });
            }
        });
        self.wait(op)?;
        let result = std::mem::take(&mut *devices.borrow_mut());
        Ok(result)
    }

    fn capture(&mut self) -> Result<Capture> {
        let sources = Rc::new(RefCell::new(HashMap::new()));
        let target = sources.clone();
        let op = self.context.introspect().get_source_info_list(move |item| {
            if let ListResult::Item(info) = item
                && let Some(name) = info.name.as_deref()
            {
                target.borrow_mut().insert(
                    info.index,
                    (
                        name.to_owned(),
                        info.description.as_deref().unwrap_or(name).to_owned(),
                        info.mute,
                    ),
                );
            }
        });
        self.wait(op)?;

        let mut capture = Capture {
            input_muted: sources
                .borrow()
                .values()
                .any(|(name, _, muted)| name == MIC && *muted),
            ..Capture::default()
        };
        let recorders = Rc::new(RefCell::new(Vec::new()));
        let target = recorders.clone();
        let op = self
            .context
            .introspect()
            .get_source_output_info_list(move |item| {
                if let ListResult::Item(info) = item
                    && let Some(client) = info.client
                    && info.owner_module.is_none()
                {
                    let sources = sources.borrow();
                    let (source, label) = sources
                        .get(&info.source)
                        .map(|(name, label, _)| (name.as_str(), label.as_str()))
                        .unwrap_or(("", "Вход недоступен"));
                    if source.strip_suffix(".monitor") == Some(BUS)
                        || info.proplist.get_str("application.name").as_deref()
                            == Some("soundboardd")
                    {
                        return;
                    }
                    let name = info
                        .proplist
                        .get_str("application.name")
                        .or_else(|| info.proplist.get_str("media.name"))
                        .or_else(|| info.name.as_deref().map(str::to_owned))
                        .unwrap_or_else(|| format!("Запись #{}", info.index));
                    target.borrow_mut().push(Recorder {
                        id: info.index,
                        client,
                        source: info.source,
                        name,
                        input_name: label.to_owned(),
                        connected: source == MIC,
                        muted: info.mute,
                        running: !info.corked,
                    });
                }
            });
        self.wait(op)?;
        capture.recorders = recorders.take();
        capture.recorders.sort_by_key(|r| r.id);
        Ok(capture)
    }

    fn move_recorder(&mut self, id: u32, destination: Option<u32>) -> Result<()> {
        let success = Rc::new(RefCell::new(false));
        let target = success.clone();
        let callback = Some(Box::new(move |ok| *target.borrow_mut() = ok) as Box<dyn FnMut(bool)>);
        let mut introspect = self.context.introspect();
        let op = if let Some(source) = destination {
            introspect.move_source_output_by_index(id, source, callback)
        } else {
            introspect.move_source_output_by_name(id, MIC, callback)
        };
        self.wait(op)?;
        if *success.borrow() {
            Ok(())
        } else {
            Err(
                "Не удалось переключить запись. Выберите soundboardd в списке входов приложения."
                    .into(),
            )
        }
    }

    fn load(&mut self, name: &str, args: &str) -> Result<u32> {
        let slot = Rc::new(RefCell::new(None));
        let target = slot.clone();
        let op = self
            .context
            .introspect()
            .load_module(name, args, move |index| {
                *target.borrow_mut() = Some(index);
            });
        self.wait(op)?;
        let index = slot
            .borrow()
            .filter(|n| *n != u32::MAX)
            .ok_or_else(|| format!("{name}: {}", self.context.errno()))?;
        Ok(index)
    }

    fn unload(&mut self, index: u32) {
        let op = self.context.introspect().unload_module(index, |_| {});
        let _ = self.wait(op);
    }

    fn clear_stale(&mut self) -> Result<()> {
        let found = Rc::new(RefCell::new(Vec::new()));
        let target = found.clone();
        let op = self.context.introspect().get_module_info_list(move |item| {
            if let ListResult::Item(info) = item {
                let (order, keys) = match info.name.as_deref() {
                    Some("module-null-sink") => (2, [format!("sink_name={BUS}"), String::new()]),
                    Some("module-remap-source") => {
                        (1, [format!("source_name={MIC}"), String::new()])
                    }
                    Some("module-loopback") => {
                        (0, [format!("sink={BUS}"), format!("node.name={MIC}")])
                    }
                    _ => return,
                };
                if info.argument.as_deref().is_some_and(|args| {
                    args.split_whitespace()
                        .any(|arg| keys.iter().any(|key| arg == key))
                }) {
                    target.borrow_mut().push((order, info.index));
                }
            }
        });
        self.wait(op)?;
        found.borrow_mut().sort_unstable();
        for (_, index) in found.take() {
            self.unload(index);
        }
        Ok(())
    }

    fn temporary_stream(&mut self, label: &str) -> Result<Stream> {
        let mut props = Proplist::new().ok_or("Не удалось создать аудиопоток")?;
        for key in ["state.restore-props", "state.restore-target"] {
            props
                .set_str(key, "false")
                .map_err(|()| "Не удалось задать свойства аудиопотока")?;
        }
        Stream::new_with_proplist(&mut self.context, label, &float_spec(), None, &mut props)
            .ok_or("Не удалось создать аудиопоток".into())
    }

    fn playback(&mut self, device: &str, label: &str) -> Result<Output> {
        let mut stream = self.temporary_stream(label)?;
        let recording = device == BUS;
        let attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: audio_bytes(if recording { 185 } else { 125 }),
            prebuf: audio_bytes(if recording { 65 } else { 45 }),
            minreq: audio_bytes(10),
            fragsize: u32::MAX,
        };
        stream
            .connect_playback(Some(device), Some(&attr), FlagSet::DONT_MOVE, None, None)
            .map_err(|error| format!("{error}"))?;
        Ok(Output { stream })
    }

    fn voice_stream(&mut self, settings: &Settings) -> Result<Stream> {
        let devices = self.devices()?;
        let input = devices
            .inputs
            .iter()
            .find(|d| {
                d.name
                    == *if settings.mic.is_empty() {
                        &devices.default_input
                    } else {
                        &settings.mic
                    }
            })
            .or_else(|| {
                if settings.mic.is_empty() {
                    devices.inputs.first()
                } else {
                    None
                }
            })
            .ok_or("Микрофон недоступен")?;
        let mut stream = self.temporary_stream("soundboardd · Голос")?;
        let attr = BufferAttr {
            maxlength: audio_bytes(250),
            tlength: u32::MAX,
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: audio_bytes(10),
        };
        stream
            .connect_record(
                Some(&input.name),
                Some(&attr),
                FlagSet::DONT_MOVE | FlagSet::ADJUST_LATENCY | FlagSet::START_UNMUTED,
            )
            .map_err(|error| format!("{error}"))?;
        Ok(stream)
    }
}

fn audio_bytes(ms: u32) -> u32 {
    RATE / 1_000 * FRAME_SIZE as u32 * ms
}

fn float_spec() -> Spec {
    Spec {
        format: Format::F32le,
        channels: 2,
        rate: RATE,
    }
}

struct Output {
    stream: Stream,
}

impl Output {
    fn writable_frames(&self) -> usize {
        if self.stream.get_state() != StreamState::Ready {
            return 0;
        }
        (self.stream.writable_size().unwrap_or(0) / FRAME_SIZE).min(BLOCK)
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.stream
            .write_copy(data, 0, SeekMode::Relative)
            .map_err(|error| format!("{error}"))
    }
}

struct VoiceInput {
    stream: Stream,
    connection: Connection,
    started_at: Instant,
    ready: bool,
    buffer: VecDeque<[f32; 2]>,
    phase: f64,
    rate: f64,
    primed: bool,
    hold: [f64; 2],
    fade: usize,
}

impl VoiceInput {
    fn open(settings: &Settings) -> Result<Self> {
        let mut connection = Connection::open()?;
        let stream = connection.voice_stream(settings)?;
        Ok(Self {
            stream,
            connection,
            started_at: Instant::now(),
            ready: false,
            buffer: VecDeque::with_capacity(VOICE_LIMIT),
            phase: 0.0,
            rate: 1.0,
            primed: false,
            hold: [0.0; 2],
            fade: 0,
        })
    }

    fn collect(&mut self) -> Result<()> {
        self.connection.pump()?;
        match self.stream.get_state() {
            StreamState::Ready => {}
            StreamState::Failed | StreamState::Terminated => {
                return Err("Микрофон отключён".into());
            }
            _ if self.started_at.elapsed() >= CONNECTION_TIMEOUT => {
                return Err("Микрофон не ответил".into());
            }
            _ => return Ok(()),
        }
        if !self.ready {
            let index = self.stream.get_index().ok_or("Микрофон недоступен")?;
            let mut volume = ChannelVolumes::default();
            volume.set(float_spec().channels, Volume::NORMAL);
            self.connection
                .context
                .introspect()
                .set_source_output_volume(index, &volume, None);
            self.ready = true;
        }
        while self.stream.readable_size().unwrap_or(0) > 0 {
            match self.stream.peek().map_err(|error| format!("{error}"))? {
                PeekResult::Empty => break,
                PeekResult::Hole(bytes) => {
                    let count = (bytes / FRAME_SIZE).min(VOICE_LIMIT);
                    self.buffer.extend(std::iter::repeat_n([0.0; 2], count));
                }
                PeekResult::Data(bytes) => {
                    let frames = bytes.as_chunks::<FRAME_SIZE>().0;
                    let recent = &frames[frames.len().saturating_sub(VOICE_LIMIT)..];
                    self.buffer
                        .extend(recent.iter().map(|&[l0, l1, l2, l3, r0, r1, r2, r3]| {
                            [
                                f32::from_le_bytes([l0, l1, l2, l3]),
                                f32::from_le_bytes([r0, r1, r2, r3]),
                            ]
                        }));
                }
            }
            self.stream.discard().map_err(|error| format!("{error}"))?;
            if self.buffer.len() > VOICE_LIMIT {
                self.buffer.truncate(VOICE_LIMIT);
            }
        }
        Ok(())
    }

    fn mix(&mut self, out: &mut [[f64; 2]], gain: f64) {
        if !self.primed {
            if self.buffer.len() < VOICE_TARGET / 2 {
                return;
            }
            self.primed = true;
        }

        let error = self.buffer.len() as f64 - VOICE_TARGET as f64;
        let desired = 1.0 + (error / (VOICE_TARGET as f64 * 32.0)).clamp(-0.01, 0.01);
        self.rate += (desired - self.rate) * 0.08;

        for frame in out {
            let sample = if self.buffer.len() >= 2 {
                let v = [
                    f64::from(self.buffer[0][0])
                        + (f64::from(self.buffer[1][0]) - f64::from(self.buffer[0][0]))
                            * self.phase,
                    f64::from(self.buffer[0][1])
                        + (f64::from(self.buffer[1][1]) - f64::from(self.buffer[0][1]))
                            * self.phase,
                ];
                self.phase += self.rate;
                while self.phase >= 1.0 {
                    self.buffer.pop_front();
                    self.phase -= 1.0;
                }
                Some(v)
            } else if self.buffer.len() == 1 {
                let v = [f64::from(self.buffer[0][0]), f64::from(self.buffer[0][1])];
                self.phase += self.rate;
                if self.phase >= 1.0 {
                    self.buffer.pop_front();
                    self.phase -= 1.0;
                }
                Some(v)
            } else {
                None
            };

            let value = match sample {
                Some(v) if self.fade == 0 => v,
                Some(v) => {
                    let t = 1.0 - self.fade as f64 / VOICE_FADE as f64;
                    self.fade -= 1;
                    [
                        self.hold[0] + (v[0] - self.hold[0]) * t,
                        self.hold[1] + (v[1] - self.hold[1]) * t,
                    ]
                }
                None => {
                    if self.fade == 0 {
                        self.fade = VOICE_FADE;
                    }
                    self.hold
                }
            };
            if let Some(v) = sample {
                self.hold = v;
            }
            frame[0] += value[0] * gain;
            frame[1] += value[1] * gain;
        }
    }
}

#[derive(Default)]
struct Route {
    sink: Option<u32>,
    microphone: Option<u32>,
    moved: HashMap<u32, (u32, u32)>,
}

impl Route {
    fn open(&mut self, connection: &mut Connection) -> Result<()> {
        if self.sink.is_some() {
            return Ok(());
        }
        let pipewire = connection.is_pipewire()?;
        self.sink = Some(connection.load("module-null-sink",
            &format!("sink_name={BUS} rate={RATE} channels=2 sink_properties=\"device.description=soundboardd-mix {SESSION_PROPERTIES}\""))?);
        let source = if pipewire {
            connection.load("module-loopback", &format!(
                "source={BUS}.monitor source_dont_move=true latency_msec=25 rate={RATE} channels=2 channel_map=front-left,front-right \
                 source_output_properties=\"node.name=soundboardd_internal node.passive=true node.dont-fallback=true {SESSION_PROPERTIES}\" \
                 sink_input_properties=\"media.class=Audio/Source node.name={MIC} node.description=soundboardd device.description=soundboardd {SESSION_PROPERTIES}\""
            ))
        } else {
            connection.load("module-remap-source", &format!(
                "master={BUS}.monitor source_name={MIC} source_properties=device.description=soundboardd rate={RATE} channels=2"
            ))
        };
        match source {
            Ok(id) => {
                self.microphone = Some(id);
                Ok(())
            }
            Err(error) => {
                self.close(connection);
                Err(error)
            }
        }
    }

    fn attach(&mut self, connection: &mut Connection, id: u32, client: u32) -> Result<()> {
        let capture = connection.capture()?;
        let recorder = capture
            .recorders
            .iter()
            .find(|r| r.id == id && r.client == client)
            .ok_or("Приложение уже завершило запись. Запустите её снова.")?;
        if !recorder.connected {
            connection.move_recorder(id, None)?;
            self.moved.insert(id, (client, recorder.source));
        }
        Ok(())
    }

    fn close(&mut self, connection: &mut Connection) {
        let moved = std::mem::take(&mut self.moved);
        if !moved.is_empty()
            && let Ok(capture) = connection.capture()
        {
            for recorder in capture.recorders.into_iter().filter(|r| r.connected) {
                if let Some(&(client, source)) = moved.get(&recorder.id)
                    && client == recorder.client
                {
                    let _ = connection.move_recorder(recorder.id, Some(source));
                }
            }
        }
        for index in [self.microphone.take(), self.sink.take()]
            .into_iter()
            .flatten()
        {
            connection.unload(index);
        }
    }
}

struct Voice {
    clip: Clip,
    file: BufReader<File>,
    position: u64,
    paused: bool,
    ended: bool,
}

impl Voice {
    fn new(clip: Clip, path: PathBuf) -> Result<Self> {
        let mut file = File::open(path).map_err(|error| error.to_string())?;
        file.seek(SeekFrom::Start(WAV_HEADER))
            .map_err(|error| error.to_string())?;
        let file = BufReader::with_capacity(RATE as usize * FILE_FRAME_SIZE, file);
        let mut voice = Self {
            clip,
            file,
            position: 0,
            paused: false,
            ended: false,
        };
        let (start, _) = voice.clip.range();
        voice.seek(start)?;
        Ok(voice)
    }

    fn seek(&mut self, frame: u64) -> Result<()> {
        let (start, end) = self.clip.range();
        let next = frame.clamp(start, end - 1);
        let offset = (i128::from(next) - i128::from(self.position)) * i128::from(FRAME_BYTES);
        let offset = i64::try_from(offset).map_err(|error| error.to_string())?;
        self.file
            .seek_relative(offset)
            .map_err(|error| error.to_string())?;
        self.position = next;
        Ok(())
    }

    fn mix(&mut self, output: &mut [[f64; 2]]) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        let (start, end) = self.clip.range();
        let mut bytes = [0; BLOCK * FILE_FRAME_SIZE];
        let mut written = 0;
        while written < output.len() {
            if self.position >= end {
                if !self.clip.looping {
                    self.ended = true;
                    break;
                }
                self.seek(start)?;
            }
            let count = (end - self.position).min((output.len() - written) as u64) as usize;
            self.file
                .read_exact(&mut bytes[..count * FILE_FRAME_SIZE])
                .map_err(|e| e.to_string())?;
            for (dst, src) in output[written..written + count]
                .iter_mut()
                .zip(bytes.as_chunks::<4>().0)
            {
                dst[0] +=
                    f64::from(i16::from_le_bytes([src[0], src[1]])) / 32768.0 * self.clip.gain;
                dst[1] +=
                    f64::from(i16::from_le_bytes([src[2], src[3]])) / 32768.0 * self.clip.gain;
            }
            self.position += count as u64;
            written += count;
        }
        if self.position >= end && !self.clip.looping {
            self.ended = true;
        }
        Ok(())
    }
}

struct Engine {
    events: Sender<Event>,
    positions: Positions,
    connection: Option<Connection>,
    monitor_connection: Option<Connection>,
    route: Route,
    local: Option<Output>,
    virtual_out: Option<Output>,
    voice_input: Option<VoiceInput>,
    voice_retry_at: Instant,
    voice_error: Option<String>,
    preview: VecDeque<u8>,
    voices: Vec<Voice>,
    settings: Settings,
    idle_since: Instant,
    last_position: Instant,
    checked_stale: bool,
    default_output: String,
    limiter: f64,
}

impl Engine {
    fn new(settings: Settings, events: Sender<Event>, positions: Positions) -> Self {
        Self {
            events,
            positions,
            settings,
            connection: None,
            monitor_connection: None,
            route: Route::default(),
            local: None,
            virtual_out: None,
            voice_input: None,
            voice_retry_at: Instant::now(),
            voice_error: None,
            preview: VecDeque::new(),
            voices: Vec::new(),
            idle_since: Instant::now(),
            last_position: Instant::now(),
            checked_stale: false,
            default_output: String::new(),
            limiter: 1.0,
        }
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn report(&self, result: Result<()>) {
        if let Err(message) = result {
            self.emit(Event::Error(message));
        }
    }

    fn connect(&mut self) -> Result<&mut Connection> {
        if self.connection.is_none() {
            let mut connection = Connection::open()?;
            if !self.checked_stale {
                connection.clear_stale()?;
                self.checked_stale = true;
            }
            self.connection = Some(connection);
        }
        Ok(self.connection.as_mut().unwrap())
    }

    fn route_status(&self) {
        self.emit(Event::Route {
            active: self.route.sink.is_some(),
            voice: self.voice_input.as_ref().is_some_and(|input| input.ready),
        });
    }

    fn run(mut self, commands: Receiver<Command>) {
        loop {
            let busy = !self.voices.is_empty() || self.local.is_some() || self.route.sink.is_some();
            let delay = if busy { 2 } else { 100 };
            match commands.recv_timeout(Duration::from_millis(delay)) {
                Ok(command) => {
                    if !self.command(command) {
                        break;
                    }
                    for _ in 0..16 {
                        match commands.try_recv() {
                            Ok(Command::Quit) => {
                                self.shutdown();
                                return;
                            }
                            Ok(command) => {
                                self.command(command);
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                self.shutdown();
                                return;
                            }
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if let Some(connection) = &mut self.connection
                && let Err(error) = connection.pump()
            {
                self.shutdown();
                self.connection = None;
                self.checked_stale = false;
                self.emit(Event::Error(error));
            }
            if let Some(connection) = &mut self.monitor_connection
                && let Err(error) = connection.pump()
            {
                self.local = None;
                self.preview.clear();
                self.monitor_connection = None;
                self.emit(Event::Error(error));
            }
            self.tick();
        }
        self.shutdown();
    }

    fn command(&mut self, command: Command) -> bool {
        let result = match command {
            Command::Quit => return false,
            Command::Devices => self.connect().and_then(Connection::devices).map(|d| {
                self.default_output = d.default_output.clone();
                self.emit(Event::Devices(d));
            }),
            Command::MoveRecorder(id, client) => {
                if self.route.sink.is_none() {
                    Err("Сначала включите «В микрофон».".into())
                } else {
                    let connection = self.connection.as_mut().unwrap();
                    let result = self.route.attach(connection, id, client);
                    if let Ok(capture) = connection.capture() {
                        self.emit(Event::Capture(capture));
                    }
                    result
                }
            }
            Command::Microphone(true) => {
                let result = self.connect().map(|_| ()).and_then(|()| {
                    let connection = self.connection.as_mut().unwrap();
                    self.route.open(connection)?;
                    if self.voice_input.is_none() {
                        self.reset_voice_input();
                    }
                    Ok(())
                });
                self.route_status();
                result
            }
            Command::Microphone(false) => {
                self.virtual_out = None;
                self.reset_voice_input();
                if let Some(connection) = &mut self.connection {
                    self.route.close(connection);
                }
                self.route_status();
                Ok(())
            }
            Command::Settings(settings) => {
                if settings.output != self.settings.output || !settings.monitor {
                    self.local = None;
                    self.preview.clear();
                }
                let voice_changed =
                    settings.voice != self.settings.voice || settings.mic != self.settings.mic;
                self.settings = settings;
                if voice_changed {
                    self.reset_voice_input();
                }
                self.route_status();
                Ok(())
            }
            Command::Trigger(clip, path, pause_if_playing) => {
                self.trigger(clip, path, pause_if_playing)
            }
            Command::Update(clip) => {
                if let Some(voice) = self.voices.iter_mut().find(|v| v.clip.id == clip.id) {
                    voice.clip = clip;
                    let (start, end) = voice.clip.range();
                    if !(start..end).contains(&voice.position) {
                        let result = voice.seek(start);
                        self.flush();
                        return {
                            self.report(result);
                            true
                        };
                    }
                }
                Ok(())
            }
            Command::Seek(id, frame) => {
                let result = self
                    .voices
                    .iter_mut()
                    .find(|v| v.clip.id == id)
                    .map_or(Ok(()), |v| v.seek(frame));
                self.flush();
                self.position();
                result
            }
            Command::Stop(id) => {
                self.voices
                    .retain(|v| id.as_ref().is_some_and(|id| id != &v.clip.id));
                self.flush();
                self.position();
                Ok(())
            }
        };
        self.report(result);
        true
    }

    fn reset_voice_input(&mut self) {
        self.voice_input = None;
        self.voice_retry_at = Instant::now();
        self.voice_error = None;
    }

    fn update_voice_input(&mut self) {
        if !self.settings.voice || self.route.sink.is_none() {
            return;
        }
        let was_ready = self.voice_input.as_ref().is_some_and(|input| input.ready);
        let result = if let Some(input) = &mut self.voice_input {
            input.collect()
        } else if Instant::now() >= self.voice_retry_at {
            VoiceInput::open(&self.settings).map(|input| self.voice_input = Some(input))
        } else {
            return;
        };
        if let Err(message) = result {
            self.voice_input = None;
            self.voice_retry_at = Instant::now() + VOICE_RETRY;
            if self.voice_error.as_ref() != Some(&message) {
                self.emit(Event::Error(message.clone()));
                self.voice_error = Some(message);
            }
        }
        let ready = self.voice_input.as_ref().is_some_and(|input| input.ready);
        if ready {
            self.voice_error = None;
        }
        if ready != was_ready {
            self.route_status();
        }
    }

    fn trigger(&mut self, clip: Clip, path: PathBuf, pause_if_playing: bool) -> Result<()> {
        if let Some(voice) = self.voices.iter_mut().find(|v| v.clip.id == clip.id) {
            if pause_if_playing {
                voice.paused = !voice.paused;
            } else {
                voice.paused = false;
                voice.seek(voice.clip.range().0)?;
            }
            self.flush();
            self.position();
            return Ok(());
        }
        if !self.settings.monitor && self.route.sink.is_none() {
            return Err("Включите прослушивание или выход «В микрофон»".into());
        }
        if self.voices.len() >= MAX_VOICES {
            return Err(format!("Уже воспроизводится {MAX_VOICES} звуков"));
        }
        self.connect()?;
        self.voices.push(Voice::new(clip, path)?);
        self.position();
        Ok(())
    }

    fn flush(&mut self) {
        self.preview.clear();
        for output in [&mut self.local, &mut self.virtual_out] {
            if let Some(output) = output
                && output.stream.get_state() == StreamState::Ready
            {
                let _ = output.stream.flush(None);
            }
        }
    }

    fn shutdown(&mut self) {
        self.local = None;
        self.virtual_out = None;
        self.voice_input = None;
        self.preview.clear();
        self.voices.clear();
        if let Some(connection) = &mut self.connection {
            self.route.close(connection);
        }
        self.route_status();
        self.position();
    }

    fn position(&mut self) {
        self.last_position = Instant::now();
        let mut positions = self.positions.write().unwrap();
        positions.clear();
        positions.extend(
            self.voices
                .iter()
                .map(|voice| (voice.clip.id.clone(), (voice.position, voice.paused))),
        );
    }

    fn send_preview(&mut self) {
        let Some(output) = &mut self.local else {
            return;
        };
        let frames = output
            .writable_frames()
            .min(self.preview.len() / FRAME_SIZE);
        if frames > 0 {
            let bytes = frames * FRAME_SIZE;
            let result = output.write(&self.preview.make_contiguous()[..bytes]);
            self.preview.drain(..bytes);
            self.report(result.map_err(|error| format!("Прослушивание: {error}")));
        }
    }

    fn tick(&mut self) {
        self.send_preview();
        let clips_playing = self.voices.iter().any(|voice| !voice.paused);
        if clips_playing {
            self.idle_since = Instant::now();
        } else if self.idle_since.elapsed() > Duration::from_millis(300) {
            self.local = None;
            self.preview.clear();
        }

        let mut errors = Vec::new();
        if clips_playing && self.settings.monitor && self.local.is_none() {
            let name = if self.settings.output.is_empty() {
                self.default_output.clone()
            } else {
                self.settings.output.clone()
            };
            if !name.is_empty() {
                let output = (|| {
                    if self.monitor_connection.is_none() {
                        self.monitor_connection = Some(Connection::open()?);
                    }
                    self.monitor_connection
                        .as_mut()
                        .unwrap()
                        .playback(&name, "soundboardd · Прослушивание")
                })();
                match output {
                    Ok(stream) => self.local = Some(stream),
                    Err(message) => {
                        self.settings.monitor = false;
                        errors.push(message);
                    }
                }
            }
        }
        let Some(connection) = &mut self.connection else {
            return;
        };
        if self.route.sink.is_some() && self.virtual_out.is_none() {
            match connection.playback(BUS, "soundboardd · Запись") {
                Ok(stream) => self.virtual_out = Some(stream),
                Err(message) => errors.push(message),
            }
        }
        if self
            .local
            .as_ref()
            .is_some_and(|out| stream_failed(&out.stream))
        {
            self.local = None;
            self.preview.clear();
            self.settings.monitor = false;
            errors.push("Выход прослушивания отключён".into());
        }
        if self.route.sink.is_some()
            && self
                .virtual_out
                .as_ref()
                .is_none_or(|out| stream_failed(&out.stream))
        {
            self.virtual_out = None;
            self.voice_input = None;
            self.route.close(connection);
            errors.push("Вход soundboardd отключён".into());
        }
        self.update_voice_input();
        if !errors.is_empty() {
            self.route_status();
            self.emit(Event::Error(errors.join("\n")));
        }

        if self.virtual_out.is_none() && self.local.is_none() {
            if !self.voices.is_empty() {
                self.voices.clear();
                self.position();
            }
            return;
        }

        for _ in 0..MAX_BLOCKS_PER_TICK {
            let Some(output) = self.virtual_out.as_ref().or(self.local.as_ref()) else {
                break;
            };
            let frames = output.writable_frames();
            if frames == 0 || !self.write_mix(frames) {
                break;
            }
        }
        self.send_preview();
        if clips_playing
            && (self.voices.is_empty() || self.last_position.elapsed() > Duration::from_millis(32))
        {
            self.position();
        }
    }

    fn write_mix(&mut self, frames: usize) -> bool {
        let mut clips_storage = [[0.0; 2]; BLOCK];
        let clips_mix = &mut clips_storage[..frames];
        let mut errors = Vec::new();
        self.voices.retain_mut(|voice| match voice.mix(clips_mix) {
            Ok(()) => !voice.ended,
            Err(error) => {
                errors.push(format!("{}: {error}", voice.clip.name));
                false
            }
        });
        for frame in clips_mix.iter_mut() {
            for sample in frame {
                *sample *= self.settings.master;
            }
        }

        let mut final_storage = [[0.0; 2]; BLOCK];
        let final_mix = &mut final_storage[..frames];
        for (dst, src) in final_mix.iter_mut().zip(clips_mix.iter()) {
            *dst = *src;
        }
        if let Some(input) = &mut self.voice_input {
            input.mix(final_mix, self.settings.voice_gain);
        }

        let peak = final_mix
            .iter()
            .flat_map(|frame| frame.iter())
            .fold(0.0_f64, |peak, sample| peak.max(sample.abs()));
        let target = if peak > 1.0 { 1.0 / peak } else { 1.0 };
        if target < self.limiter {
            self.limiter = target;
        } else {
            self.limiter += (1.0 - self.limiter) * 0.02;
        }
        for mix in [&mut *clips_mix, &mut *final_mix] {
            for frame in mix.iter_mut() {
                for sample in frame {
                    *sample *= self.limiter;
                }
            }
        }

        let mut storage = [0; BLOCK * FRAME_SIZE];
        let bytes = &mut storage[..frames * FRAME_SIZE];
        encode_mix(final_mix, bytes);
        if self.virtual_out.is_some() && self.local.is_some() {
            let mut preview_storage = [0; BLOCK * FRAME_SIZE];
            let preview_bytes = &mut preview_storage[..bytes.len()];
            encode_mix(clips_mix, preview_bytes);
            let overflow =
                (self.preview.len() + preview_bytes.len()).saturating_sub(PREVIEW_BACKLOG);
            self.preview.drain(..overflow);
            self.preview.extend(preview_bytes.iter().copied());
        }
        let output = self.virtual_out.as_mut().or(self.local.as_mut()).unwrap();
        let written = output.write(bytes).map_err(|error| errors.push(error));
        if !errors.is_empty() {
            self.emit(Event::Error(errors.join("\n")));
        }
        written.is_ok()
    }
}

fn encode_mix(mix: &[[f64; 2]], bytes: &mut [u8]) {
    for (frame, buffer) in mix.iter().zip(bytes.as_chunks_mut::<FRAME_SIZE>().0) {
        for (sample, chunk) in frame.iter().zip(buffer.as_chunks_mut::<4>().0) {
            let amplitude = if sample.is_nan() {
                0.0
            } else {
                sample.clamp(-1.0, 1.0)
            };
            *chunk = (amplitude as f32).to_le_bytes();
        }
    }
}

fn stream_failed(stream: &Stream) -> bool {
    matches!(
        stream.get_state(),
        StreamState::Failed | StreamState::Terminated
    )
}
