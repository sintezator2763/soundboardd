use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

pub const RATE: u32 = 48_000;
pub const FRAME_BYTES: u64 = 4;
pub const WAV_HEADER: u64 = 44;
const PEAK_COUNT: usize = 1800;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Clip {
    pub id: String,
    pub name: String,
    pub original: String,
    pub collection: String,
    pub favorite: bool,
    pub looping: bool,
    pub gain: f64,
    pub hotkey: String,
    pub frames: u64,
    pub start: u64,
    pub end: u64,
    pub peaks: Vec<f32>,
}

impl Default for Clip {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            original: String::new(),
            collection: String::new(),
            favorite: false,
            looping: false,
            gain: 1.0,
            hotkey: String::new(),
            frames: 0,
            start: 0,
            end: 0,
            peaks: Vec::new(),
        }
    }
}

impl Clip {
    pub fn path(&self, root: &Path) -> PathBuf {
        root.join("sounds").join(format!("{}.wav", self.id))
    }

    pub fn range(&self) -> (u64, u64) {
        let start = self.start.min(self.frames.saturating_sub(1));
        let end = if self.end == 0 {
            self.frames
        } else {
            self.end.min(self.frames)
        };
        (start, end.max(start + 1).min(self.frames))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub monitor: bool,
    pub master: f64,
    pub mic: String,
    pub output: String,
    pub voice: bool,
    pub voice_gain: f64,
    pub global_shortcuts: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            monitor: true,
            master: 1.0,
            mic: String::new(),
            output: String::new(),
            voice: true,
            voice_gain: 1.0,
            global_shortcuts: false,
        }
    }
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Library {
    pub settings: Settings,
    pub collections: Vec<String>,
    pub clips: Vec<Clip>,
}

impl Library {
    pub fn load(root: &Path) -> Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root.join("sounds"))
            .map_err(|e| e.to_string())?;
        let path = root.join("library.json");
        let lib: Self = match fs::read(&path) {
            Ok(raw) => {
                serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.to_string()),
        };
        if lib.clips.iter().any(|clip| {
            clip.id.is_empty()
                || !clip.id.bytes().all(|b| b.is_ascii_hexdigit())
                || clip.frames == 0
        }) {
            return Err("В библиотеке есть повреждённые записи".into());
        }
        Ok(lib)
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let temporary = root.join(".library.json.tmp");
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let result = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temporary)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, root.join("library.json"))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result.map_err(|e| e.to_string())
    }
}

struct SaveRequest {
    library: Library,
    remove: Vec<PathBuf>,
}

pub struct Writer {
    tx: Sender<SaveRequest>,
    pub errors: Receiver<String>,
}

impl Writer {
    pub fn start(root: PathBuf) -> (Self, JoinHandle<()>) {
        let (tx, writes) = mpsc::channel::<SaveRequest>();
        let (report, errors) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut pending = Vec::new();
            for mut write in writes {
                pending.append(&mut write.remove);
                if let Err(error) = write.library.save(&root) {
                    let _ = report.send(format!("Не удалось сохранить библиотеку. {error}"));
                    continue;
                }
                pending.retain(|file| match fs::remove_file(file) {
                    Ok(()) => false,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                    Err(error) => {
                        let _ = report.send(format!("Не удалось удалить файл. {error}"));
                        true
                    }
                });
            }
        });
        (Self { tx, errors }, thread)
    }

    pub fn save(&self, library: &Library, remove: Vec<PathBuf>) -> Result<()> {
        self.tx
            .send(SaveRequest {
                library: library.clone(),
                remove,
            })
            .map_err(|_| "Поток сохранения остановился".into())
    }
}

pub fn default_root() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or("Не задана переменная HOME")?;
    Ok(PathBuf::from(home).join(".config/soundboardd"))
}

pub fn import(path: &Path, root: &Path, collection: String) -> Result<Clip> {
    let id = format!(
        "{:x}{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos(),
        std::process::id()
    );
    let mut clip = Clip {
        id,
        name: path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        original: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        collection,
        ..Clip::default()
    };
    if clip.name.is_empty() {
        clip.name = "Без названия".into();
    }
    let destination = clip.path(root);
    let temporary = destination.with_extension("part");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|e| e.to_string())?;
    let result = decode(path, file).and_then(|(frames, peaks)| {
        clip.frames = frames;
        clip.peaks = peaks;
        fs::rename(&temporary, &destination).map_err(|e| e.to_string())
    });
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result.map(|()| clip)
}

fn decode(path: &Path, file: File) -> Result<(u64, Vec<f32>)> {
    use symphonia::core::{
        audio::SampleBuffer,
        codecs::{CODEC_TYPE_NULL, CODEC_TYPE_OPUS, DecoderOptions},
        errors::Error,
        formats::FormatOptions,
        io::MediaSourceStream,
        meta::MetadataOptions,
        probe::Hint,
    };

    let media = File::open(path).map_err(|e| e.to_string())?;
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe()
        .format(
            &hint,
            MediaSourceStream::new(Box::new(media), Default::default()),
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &MetadataOptions::default(),
        )
        .map_err(|e| e.to_string())?
        .format;
    let track = format
        .tracks()
        .iter()
        .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
        .ok_or("Аудиодорожка не найдена")?;
    let track_id = track.id;
    let opus = track.codec_params.codec == CODEC_TYPE_OPUS;
    let mut decoder = if opus {
        None
    } else {
        Some(
            symphonia::default::get_codecs()
                .make(&track.codec_params, &DecoderOptions::default())
                .map_err(|e| e.to_string())?,
        )
    };
    let opus_channels = track
        .codec_params
        .channels
        .map(|channels| channels.count())
        .unwrap_or(2);
    let mut opus_decoder = if opus {
        let channels = match opus_channels {
            1 => opus::Channels::Mono,
            2 => opus::Channels::Stereo,
            _ => return Err("Для Opus поддерживаются моно и стерео".into()),
        };
        Some(opus::Decoder::new(RATE, channels).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let mut opus_pre_skip = track.codec_params.delay.unwrap_or(0) as usize;
    let mut opus_samples = vec![0.0; if opus { 5_760 * opus_channels } else { 0 }];

    let mut output = WavWriter::new(file).map_err(|e| e.to_string())?;
    let mut previous = None;
    let mut input_rate = None;
    let mut phase = 0u64;
    let mut had_decode_error = false;
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.to_string()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let mut sample_buffer;
        let (samples, channels, rate) = if let Some(decoder) = &mut opus_decoder {
            let count = decoder
                .decode_float(packet.buf(), &mut opus_samples, false)
                .map_err(|e| e.to_string())?;
            let start = (packet.trim_start() as usize).max(opus_pre_skip).min(count);
            opus_pre_skip = opus_pre_skip.saturating_sub(start);
            let end = count.saturating_sub(packet.trim_end() as usize).max(start);
            (
                &opus_samples[start * opus_channels..end * opus_channels],
                opus_channels,
                RATE,
            )
        } else {
            let audio = match decoder.as_mut().unwrap().decode(&packet) {
                Ok(audio) => audio,
                Err(Error::DecodeError(_)) => {
                    had_decode_error = true;
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };
            let spec = *audio.spec();
            sample_buffer = SampleBuffer::<f32>::new(audio.capacity() as u64, spec);
            sample_buffer.copy_interleaved_ref(audio);
            (sample_buffer.samples(), spec.channels.count(), spec.rate)
        };
        if channels == 0 || rate == 0 {
            return Err("Некорректный формат аудиодорожки".into());
        }
        if *input_rate.get_or_insert(rate) != rate {
            return Err("Частота дискретизации меняется внутри файла".into());
        }
        for frame in samples.chunks_exact(channels) {
            let current = stereo(frame);
            if let Some(last) = previous {
                output
                    .resample(last, current, rate, &mut phase)
                    .map_err(|e| e.to_string())?;
            }
            previous = Some(current);
        }
    }
    if let (Some(last), Some(rate)) = (previous, input_rate) {
        output
            .resample(last, last, rate, &mut phase)
            .map_err(|e| e.to_string())?;
    }
    if output.frames == 0 {
        return Err(if had_decode_error {
            "Аудиодорожка повреждена"
        } else {
            "Аудиодорожка пуста"
        }
        .into());
    }
    output.finish().map_err(|e| e.to_string())
}

fn stereo(frame: &[f32]) -> [f32; 2] {
    if frame.len() == 1 {
        return [frame[0]; 2];
    }
    if frame.len() == 2 {
        return [frame[0], frame[1]];
    }
    let rest = frame[2..].iter().sum::<f32>() * 0.5;
    let divisor = 1.0 + (frame.len() - 2) as f32 * 0.5;
    [(frame[0] + rest) / divisor, (frame[1] + rest) / divisor]
}

struct WavWriter {
    file: BufWriter<File>,
    frames: u64,
    peaks: Vec<f32>,
    peak: f32,
    peak_span: u64,
    peak_frames: u64,
}

impl WavWriter {
    fn new(file: File) -> io::Result<Self> {
        let mut file = BufWriter::with_capacity(64 * 1024, file);
        file.write_all(&[0; WAV_HEADER as usize])?;
        Ok(Self {
            file,
            frames: 0,
            peaks: Vec::new(),
            peak: 0.0,
            peak_span: 128,
            peak_frames: 0,
        })
    }

    fn resample(
        &mut self,
        last: [f32; 2],
        next: [f32; 2],
        source_rate: u32,
        phase: &mut u64,
    ) -> io::Result<()> {
        while *phase < u64::from(RATE) {
            let fraction = *phase as f32 / RATE as f32;
            self.write([
                last[0] + fraction * (next[0] - last[0]),
                last[1] + fraction * (next[1] - last[1]),
            ])?;
            *phase += u64::from(source_rate);
        }
        *phase -= u64::from(RATE);
        Ok(())
    }

    fn write(&mut self, [left, right]: [f32; 2]) -> io::Result<()> {
        if self.frames >= (u64::from(u32::MAX) - 36) / FRAME_BYTES {
            return Err(io::Error::other("Файл превышает лимит WAV (4 ГБ)"));
        }
        let left = left.clamp(-1.0, 1.0);
        let right = right.clamp(-1.0, 1.0);
        let left_sample = ((left * 32767.0).round() as i16).to_le_bytes();
        let right_sample = ((right * 32767.0).round() as i16).to_le_bytes();
        self.file.write_all(&[
            left_sample[0],
            left_sample[1],
            right_sample[0],
            right_sample[1],
        ])?;
        self.peak = self.peak.max(left.abs()).max(right.abs());
        self.peak_frames += 1;
        if self.peak_frames == self.peak_span {
            self.peaks.push(self.peak);
            self.peak = 0.0;
            self.peak_frames = 0;
            if self.peaks.len() == PEAK_COUNT * 2 {
                self.peaks = self
                    .peaks
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| p[0].max(p[1]))
                    .collect();
                self.peak_span *= 2;
            }
        }
        self.frames += 1;
        Ok(())
    }

    fn finish(mut self) -> io::Result<(u64, Vec<f32>)> {
        if self.peak_frames > 0 {
            self.peaks.push(self.peak);
        }
        let size = (self.frames * FRAME_BYTES) as u32;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(b"RIFF")?;
        self.file.write_all(&(size + 36).to_le_bytes())?;
        self.file.write_all(b"WAVEfmt ")?;
        self.file.write_all(&16u32.to_le_bytes())?;
        self.file.write_all(&[1, 0, 2, 0])?;
        self.file.write_all(&RATE.to_le_bytes())?;
        self.file
            .write_all(&(RATE * FRAME_BYTES as u32).to_le_bytes())?;
        self.file.write_all(&[4, 0, 16, 0])?;
        self.file.write_all(b"data")?;
        self.file.write_all(&size.to_le_bytes())?;
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        Ok((self.frames, self.peaks))
    }
}
