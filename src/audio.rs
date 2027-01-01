//! Захват звука (системный звук и микрофон), сжатие в AAC и буфер пакетов.
//!
//! Каждый источник живёт в своём потоке: WASAPI -> выравнивание по часам ->
//! кодер AAC -> кольцевой буфер. Если источники сводятся в одну дорожку,
//! между выравниванием и кодером стоит общий смеситель (`Mixer`). Время у звука и видео общее: счётчик
//! QueryPerformanceCounter в единицах по 100 нс.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::core::Result;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::ring::Ring;

pub const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// Байт на один отсчёт обоих каналов (16 бит, стерео).
const BLOCK: usize = 4;
/// Кадр AAC — 1024 отсчёта.
const FRAME_SAMPLES: u64 = 1024;
const FRAME_BYTES: usize = FRAME_SAMPLES as usize * BLOCK;
/// Битрейт AAC в байтах в секунду (160 кбит/с).
const AAC_BYTES_PER_SEC: u32 = 20_000;
/// Расхождение со временем устройства, которое ещё не исправляем (30 мс).
const TOLERANCE: i64 = 300_000;

/// Текущее время общих часов, в единицах по 100 нс.
pub fn now() -> i64 {
    unsafe {
        let (mut counter, mut frequency) = (0i64, 0i64);
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
        (counter as i128 * 10_000_000 / frequency.max(1) as i128) as i64
    }
}

fn samples_to_time(samples: u64) -> i64 {
    (samples as i128 * 10_000_000 / RATE as i128) as i64
}

fn time_to_samples(time: i64) -> u64 {
    (time.max(0) as i128 * RATE as i128 / 10_000_000) as u64
}

/// Превращает пакеты устройства в непрерывный поток отсчётов.
///
/// Устройство молчит, когда ничего не играет, и его часы понемногу расходятся
/// с общими. Здесь паузы заполняются тишиной, а расхождение исправляется
/// вставкой или выбрасыванием отсчётов, поэтому время любого отсчёта —
/// просто начало плюс его номер, и звук не уплывает от видео.
pub struct Timeline {
    anchor: i64,
    /// Сколько отсчётов добавлено с начала.
    total: u64,
    /// Сколько отсчётов уже выдано кадрами.
    consumed: u64,
    pending: Vec<u8>,
    pub silence_samples: u64,
    pub dropped_samples: u64,
}

impl Timeline {
    pub fn new(anchor: i64) -> Self {
        Self { anchor, total: 0, consumed: 0, pending: Vec::new(), silence_samples: 0, dropped_samples: 0 }
    }

    /// Время сразу за последним добавленным отсчётом.
    pub fn end_time(&self) -> i64 {
        self.anchor + samples_to_time(self.total)
    }

    fn add_silence(&mut self, samples: u64) {
        // Больше минуты тишиной не заполняем: такой разрыв проще пропустить.
        if samples > RATE as u64 * 60 {
            self.anchor += samples_to_time(samples);
            return;
        }
        self.pending.resize(self.pending.len() + samples as usize * BLOCK, 0);
        self.total += samples;
        self.silence_samples += samples;
    }

    /// Добавляет пакет, начавшийся в момент `position`. `data == None` — тишина.
    pub fn push(&mut self, position: i64, data: Option<&[u8]>, mut frames: usize) {
        let mut skip = 0;
        let diff = position - self.end_time();
        if diff > TOLERANCE {
            self.add_silence(time_to_samples(diff));
        } else if diff < -TOLERANCE {
            skip = (time_to_samples(-diff) as usize).min(frames);
            self.dropped_samples += skip as u64;
        }
        frames -= skip;
        match data {
            Some(bytes) => self.pending.extend_from_slice(&bytes[skip * BLOCK..(skip + frames) * BLOCK]),
            None => self.pending.resize(self.pending.len() + frames * BLOCK, 0),
        }
        self.total += frames as u64;
    }

    /// Заполняет тишиной до момента `time`, если поток до него не дошёл.
    pub fn fill_silence_until(&mut self, time: i64) {
        let gap = time - self.end_time();
        if gap > 0 {
            self.add_silence(time_to_samples(gap));
        }
    }

    /// Забирает очередной кадр из 1024 отсчётов вместе с его временем.
    pub fn pop_frame(&mut self) -> Option<(i64, Vec<u8>)> {
        if self.pending.len() < FRAME_BYTES {
            return None;
        }
        let time = self.anchor + samples_to_time(self.consumed);
        let frame: Vec<u8> = self.pending.drain(..FRAME_BYTES).collect();
        self.consumed += FRAME_SAMPLES;
        Some((time, frame))
    }
}

/// Сколько смеситель ждёт отставший источник, в отсчётах (300 мс).
const MIX_WAIT: u64 = RATE as u64 * 3 / 10;

/// Складывает звук нескольких источников в один поток.
///
/// У каждого источника свои кадры со своим временем; здесь они ложатся на
/// общую сетку отсчётов и суммируются. Готовым считается участок, до которого
/// дошли все источники; если один из них отстал (устройство отключили),
/// его не ждут дольше `MIX_WAIT`.
pub struct Mixer {
    anchor: i64,
    /// Сколько отсчётов уже выдано.
    base: u64,
    /// Сумма ещё не выданных отсчётов, начиная с `base` (по два канала).
    sum: Vec<i16>,
    /// До какого отсчёта дошёл каждый источник.
    filled: Vec<u64>,
}

impl Mixer {
    pub fn new(anchor: i64, sources: usize) -> Self {
        Self { anchor, base: 0, sum: Vec::new(), filled: vec![0; sources] }
    }

    /// Добавляет кадр источника, начавшийся в момент `time`.
    pub fn add(&mut self, source: usize, time: i64, pcm: &[u8]) {
        let samples = (pcm.len() / BLOCK) as i64;
        // До ближайшего отсчёта; кадры одного источника при этом должны
        // стыковаться точно, иначе на стыке будет щелчок.
        let mut first = ((time - self.anchor) as i128 * RATE as i128 + 5_000_000).div_euclid(10_000_000) as i64;
        if (first - self.filled[source] as i64).abs() <= 2 {
            first = self.filled[source] as i64;
        }
        // Все источники ушли далеко вперёд (компьютер спал): начинаем с нового места.
        if first > self.base as i64 + RATE as i64 * 5 && self.filled.iter().all(|&f| f <= self.base + MIX_WAIT) {
            self.base = first as u64;
            self.sum.clear();
        }
        for (i, sample) in pcm.chunks_exact(2).enumerate() {
            let position = first + (i / 2) as i64;
            if position < self.base as i64 {
                continue; // этот участок уже выдан без отставшего источника
            }
            let index = (position as u64 - self.base) as usize * 2 + i % 2;
            if self.sum.len() <= index {
                self.sum.resize(index + 1, 0);
            }
            self.sum[index] = self.sum[index].saturating_add(i16::from_le_bytes([sample[0], sample[1]]));
        }
        self.filled[source] = self.filled[source].max((first + samples).max(0) as u64);
    }

    /// Забирает очередной сведённый кадр из 1024 отсчётов вместе с его временем.
    pub fn pop_frame(&mut self) -> Option<(i64, Vec<u8>)> {
        let end = self.base + FRAME_SAMPLES;
        let slowest = self.filled.iter().copied().min().unwrap_or(0);
        let fastest = self.filled.iter().copied().max().unwrap_or(0);
        if slowest < end && fastest < end + MIX_WAIT {
            return None;
        }
        let take = (FRAME_SAMPLES as usize * 2).min(self.sum.len());
        let mut frame: Vec<u8> = self.sum.drain(..take).flat_map(i16::to_le_bytes).collect();
        frame.resize(FRAME_BYTES, 0);
        let time = self.anchor + samples_to_time(self.base);
        self.base = end;
        Some((time, frame))
    }
}

/// Общая дорожка нескольких источников: смеситель, кодер и буфер пакетов.
struct MixSink {
    mixer: Mixer,
    encoder: Option<AacEncoder>,
    ring: Arc<Mutex<Ring>>,
    media_type: Arc<Mutex<Vec<u8>>>,
}

/// Куда источник отдаёт свои кадры.
enum Output {
    /// В собственную дорожку.
    Own { encoder: AacEncoder, ring: Arc<Mutex<Ring>> },
    /// В общую дорожку, под своим номером.
    Mixed { sink: Arc<Mutex<MixSink>>, index: usize },
}

impl Output {
    fn write(&mut self, time: i64, frame: &[u8], stats: &Stats) -> Result<()> {
        match self {
            Output::Own { encoder, ring } => encoder.encode(time, frame, |bytes, time, duration| {
                ring.lock().unwrap().push(bytes, time, duration, true);
                stats.packets.fetch_add(1, Ordering::Relaxed);
            }),
            Output::Mixed { sink, index } => {
                let mut guard = sink.lock().unwrap();
                let sink = &mut *guard;
                sink.mixer.add(*index, time, frame);
                while let Some((time, mixed)) = sink.mixer.pop_frame() {
                    if sink.encoder.is_none() {
                        let encoder = AacEncoder::new()?;
                        *sink.media_type.lock().unwrap() = encoder.media_type.clone();
                        sink.encoder = Some(encoder);
                    }
                    let ring = &sink.ring;
                    sink.encoder.as_mut().unwrap().encode(time, &mixed, |bytes, time, duration| {
                        ring.lock().unwrap().push(bytes, time, duration, true);
                        stats.packets.fetch_add(1, Ordering::Relaxed);
                    })?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum Source {
    /// Всё, что играет на устройстве вывода по умолчанию.
    System,
    /// Микрофон по умолчанию.
    Microphone,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::System => "системный звук",
            Source::Microphone => "микрофон",
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub packets: AtomicU64,
    pub silence_samples: AtomicU64,
    pub dropped_samples: AtomicU64,
    /// Сколько раз устройство открывалось (больше одного — переподключения).
    pub opened: AtomicU64,
    /// Задержка первого пакета относительно общих часов, в 100 нс.
    pub first_delay: AtomicU64,
}

/// Работающий источник звука. У сведённых источников буфер и формат общие.
pub struct Track {
    pub source: Source,
    pub ring: Arc<Mutex<Ring>>,
    /// Описание формата AAC для записи в MP4 (пусто, пока кодер не создан).
    pub media_type: Arc<Mutex<Vec<u8>>>,
    pub stats: Arc<Stats>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn new_ring(window_secs: u32) -> Arc<Mutex<Ring>> {
    // Места с запасом: кадры AAC бывают заметно больше среднего.
    let capacity = AAC_BYTES_PER_SEC as usize * window_secs as usize * 2 + (64 << 10);
    Arc::new(Mutex::new(Ring::new(capacity, window_secs)))
}

/// Запускает источники, сведённые в одну дорожку.
pub fn start_mixed(sources: &[Source], window_secs: u32, stop: Arc<AtomicBool>) -> Vec<Track> {
    let ring = new_ring(window_secs);
    let media_type = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::new(Mutex::new(MixSink {
        mixer: Mixer::new(now(), sources.len()),
        encoder: None,
        ring: ring.clone(),
        media_type: media_type.clone(),
    }));
    sources
        .iter()
        .enumerate()
        .map(|(index, &source)| {
            let stats = Arc::new(Stats::default());
            let thread = {
                let (sink, stats, stop) = (SendSink(sink.clone()), stats.clone(), stop.clone());
                std::thread::spawn(move || {
                    let sink = sink;
                    run(source, Output::Mixed { sink: sink.0, index }, &stats, stop)
                })
            };
            Track { source, ring: ring.clone(), media_type: media_type.clone(), stats, thread: Some(thread) }
        })
        .collect()
}

/// Кодер внутри общей дорожки — объект COM свободной модели: им можно
/// пользоваться из любого потока, если вызовы идут по очереди (их стережёт замок).
struct SendSink(Arc<Mutex<MixSink>>);
unsafe impl Send for SendSink {}

/// Буферы и форматы дорожек для записи клипа: сведённые источники дают одну.
pub fn clip_tracks(tracks: &[Track]) -> Vec<(Arc<Mutex<Ring>>, Arc<Mutex<Vec<u8>>>)> {
    let mut unique: Vec<(Arc<Mutex<Ring>>, Arc<Mutex<Vec<u8>>>)> = Vec::new();
    for track in tracks {
        if !unique.iter().any(|(ring, _)| Arc::ptr_eq(ring, &track.ring)) {
            unique.push((track.ring.clone(), track.media_type.clone()));
        }
    }
    unique
}

impl Track {
    pub fn start(source: Source, window_secs: u32, stop: Arc<AtomicBool>) -> Self {
        let ring = new_ring(window_secs);
        let media_type = Arc::new(Mutex::new(Vec::new()));
        let stats = Arc::new(Stats::default());
        let thread = {
            let (ring, media_type, stats) = (ring.clone(), media_type.clone(), stats.clone());
            std::thread::spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let encoder = match AacEncoder::new() {
                    Ok(e) => e,
                    Err(e) => return eprintln!("{}: кодер AAC не создан: {e}", source.label()),
                };
                *media_type.lock().unwrap() = encoder.media_type.clone();
                run(source, Output::Own { encoder, ring }, &stats, stop)
            })
        };
        Self { source, ring, media_type, stats, thread: Some(thread) }
    }

    pub fn join(&mut self) {
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(source: Source, mut output: Output, stats: &Stats, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut timeline = Timeline::new(now());
    let mut complained = false;
    while !stop.load(Ordering::Relaxed) {
        let result = capture(source, &mut timeline, &mut output, stats, &stop);
        if let Err(e) = result {
            if !complained {
                eprintln!("{}: устройство недоступно ({e}); жду, пока появится", source.label());
                complained = true;
            }
            // Устройство отключили или сменили: пробуем открыть заново.
            for _ in 0..20 {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn capture(
    source: Source,
    timeline: &mut Timeline,
    output: &mut Output,
    stats: &Stats,
    stop: &AtomicBool,
) -> Result<()> {
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let (flow, loopback) = match source {
            Source::System => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
            Source::Microphone => (eCapture, 0),
        };
        let device = enumerator.GetDefaultAudioEndpoint(flow, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        // Просим Windows саму привести звук к нашему формату: 48 кГц, 16 бит, стерео.
        let format = WAVEFORMATEX {
            wFormatTag: 1, // PCM
            nChannels: CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * BLOCK as u32,
            nBlockAlign: BLOCK as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            loopback | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000, // буфер устройства на 200 мс
            0,
            &format,
            None,
        )?;
        let reader: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        stats.opened.fetch_add(1, Ordering::Relaxed);

        // Отладка: несжатый звук источника в файл (микрофон — с окончанием .mic),
        // чтобы сравнить его с тем, что попало в клип.
        let mut dump = match (source, std::env::var("CLIPPER_DUMP_PCM")) {
            (Source::System, Ok(path)) => std::fs::File::create(path).ok(),
            (Source::Microphone, Ok(path)) => std::fs::File::create(path + ".mic").ok(),
            _ => None,
        };
        let mut dump_started = false;

        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
            while reader.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut position) = (0u32, 0u32, 0u64);
                reader.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut position))?;
                let current = now();
                let position = if position != 0 { position as i64 } else { current };
                if stats.first_delay.load(Ordering::Relaxed) == 0 {
                    stats.first_delay.store((current - position).max(1) as u64, Ordering::Relaxed);
                }
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let bytes = (!silent).then(|| std::slice::from_raw_parts(data, frames as usize * BLOCK));
                timeline.push(position, bytes, frames as usize);
                reader.ReleaseBuffer(frames)?;
            }
            // Когда ничего не играет, пакетов нет вовсе: дописываем тишину сами,
            // чтобы дорожка в клипе была без дыр.
            let current = now();
            if current - timeline.end_time() > 2_000_000 {
                timeline.fill_silence_until(current - 1_000_000);
            }
            while let Some((time, frame)) = timeline.pop_frame() {
                if let Some(file) = dump.as_mut() {
                    use std::io::Write;
                    if !dump_started {
                        dump_started = true;
                        println!("PCMSTART {} {time}", matches!(source, Source::Microphone) as u8);
                    }
                    let _ = file.write_all(&frame);
                }
                output.write(time, &frame, stats)?;
            }
            stats.silence_samples.store(timeline.silence_samples, Ordering::Relaxed);
            stats.dropped_samples.store(timeline.dropped_samples, Ordering::Relaxed);
        }
        let _ = client.Stop();
        Ok(())
    }
}

/// Кодер AAC из состава Windows.
struct AacEncoder {
    transform: IMFTransform,
    output_size: u32,
    /// Выходной формат в виде блока байтов: его можно передать в другой поток.
    media_type: Vec<u8>,
}

impl AacEncoder {
    fn new() -> Result<Self> {
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, BLOCK as u32)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * BLOCK as u32)?;

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SEC)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // кадры без обёртки
            output.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?; // AAC-LC

            transform.SetInputType(0, &input, 0)?;
            transform.SetOutputType(0, &output, 0)?;

            // Кодер дополняет формат служебными данными, без которых MP4 не собрать.
            let current = transform.GetOutputCurrentType(0)?;
            let mut media_type = vec![0u8; MFGetAttributesAsBlobSize(&current)? as usize];
            MFGetAttributesAsBlob(&current, &mut media_type)?;

            let output_size = transform.GetOutputStreamInfo(0)?.cbSize.max(8192);
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { transform, output_size, media_type })
        }
    }

    /// Сжимает один кадр; готовые пакеты отдаёт в `sink(байты, время, длительность)`.
    fn encode(&mut self, time: i64, pcm: &[u8], mut sink: impl FnMut(&[u8], i64, i64)) -> Result<()> {
        unsafe {
            let duration = samples_to_time(FRAME_SAMPLES);
            let buffer = MFCreateMemoryBuffer(pcm.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, pcm.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(pcm.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            self.transform.ProcessInput(0, &sample, 0)?;

            loop {
                let out_sample = MFCreateSample()?;
                out_sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
                output[0].pSample = std::mem::ManuallyDrop::new(Some(out_sample));
                let mut status = 0u32;
                let result = self.transform.ProcessOutput(0, &mut output, &mut status);
                let produced = std::mem::ManuallyDrop::take(&mut output[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut output[0].pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e),
                }
                let Some(produced) = produced else { return Ok(()) };
                let out_time = produced.GetSampleTime().unwrap_or(time);
                let out_duration = produced.GetSampleDuration().unwrap_or(duration);
                let out_buffer = produced.ConvertToContiguousBuffer()?;
                let mut out_ptr = std::ptr::null_mut();
                let mut len = 0u32;
                out_buffer.Lock(&mut out_ptr, None, Some(&mut len))?;
                sink(std::slice::from_raw_parts(out_ptr, len as usize), out_time, out_duration);
                out_buffer.Unlock()?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;

    fn frames(timeline: &mut Timeline) -> Vec<(i64, Vec<u8>)> {
        std::iter::from_fn(|| timeline.pop_frame()).collect()
    }

    fn pcm(value: i16, samples: usize) -> Vec<u8> {
        std::iter::repeat(value.to_le_bytes()).take(samples * 2).flatten().collect()
    }

    fn first_sample(frame: &[u8], sample: usize) -> i16 {
        i16::from_le_bytes([frame[sample * BLOCK], frame[sample * BLOCK + 1]])
    }

    #[test]
    fn mixer_sums_sources_on_a_common_grid() {
        let mut m = Mixer::new(0, 2);
        // Второй источник начинается на 100 отсчётов позже первого.
        let late = samples_to_time(100);
        for i in 0..4u64 {
            m.add(0, samples_to_time(i * 1024), &pcm(1000, 1024));
            m.add(1, late + samples_to_time(i * 1024), &pcm(200, 1024));
        }
        let (time, frame) = m.pop_frame().unwrap();
        assert_eq!(time, 0);
        assert_eq!(first_sample(&frame, 0), 1000);
        assert_eq!(first_sample(&frame, 99), 1000);
        assert_eq!(first_sample(&frame, 100), 1200);
        // Стыки кадров второго источника без щелчков: везде ровно сумма.
        let mut all = frame;
        while let Some((_, frame)) = m.pop_frame() {
            all.extend(frame);
        }
        assert_eq!(all.len(), 4 * FRAME_BYTES);
        assert!((100..4096).all(|s| first_sample(&all, s) == 1200));
    }

    #[test]
    fn mixer_clips_instead_of_wrapping() {
        let mut m = Mixer::new(0, 2);
        m.add(0, 0, &pcm(30_000, 1024));
        m.add(1, 0, &pcm(30_000, 1024));
        let (_, frame) = m.pop_frame().unwrap();
        assert_eq!(first_sample(&frame, 0), i16::MAX);
    }

    #[test]
    fn mixer_does_not_wait_for_missing_source_forever() {
        let mut m = Mixer::new(0, 2);
        // Микрофон отключён: приходит только первый источник.
        m.add(0, 0, &pcm(500, 1024));
        assert!(m.pop_frame().is_none());
        for i in 1..20u64 {
            m.add(0, samples_to_time(i * 1024), &pcm(500, 1024));
        }
        let out: Vec<_> = std::iter::from_fn(|| m.pop_frame()).collect();
        // Выдано всё, кроме последних 300 мс ожидания.
        assert_eq!(out.len(), (20 * 1024 - MIX_WAIT as usize) / 1024);
        assert_eq!(out[1].0 - out[0].0, 213_333);
        assert!(out.iter().all(|(_, f)| first_sample(f, 0) == 500));
        // Источник вернулся с опозданием: выданный участок не трогаем, новый сводим.
        m.add(1, samples_to_time(19 * 1024), &pcm(7, 1024));
        m.add(0, samples_to_time(20 * 1024), &pcm(500, 1024));
        m.add(1, samples_to_time(20 * 1024), &pcm(7, 1024));
        let rest: Vec<_> = std::iter::from_fn(|| m.pop_frame()).collect();
        assert_eq!(first_sample(&rest.last().unwrap().1, 0), 507);
    }

    #[test]
    fn continuous_packets_keep_exact_spacing() {
        let mut t = Timeline::new(1_000_000);
        let packet = vec![7u8; 480 * BLOCK]; // 10 мс
        for i in 0..100 {
            // Время устройства слегка дрожит, но в пределах допуска.
            t.push(1_000_000 + i * 10 * MS + (i % 3) * MS, Some(&packet), 480);
        }
        let out = frames(&mut t);
        assert_eq!(out.len(), 46); // 48000 отсчётов / 1024
        assert_eq!(out[0].0, 1_000_000);
        assert_eq!(out[1].0 - out[0].0, 213_333);
        assert_eq!(t.silence_samples, 0);
        assert_eq!(t.dropped_samples, 0);
        assert!(out.iter().all(|(_, f)| f.iter().all(|&b| b == 7)));
    }

    #[test]
    fn gap_is_filled_with_silence() {
        let mut t = Timeline::new(0);
        let packet = vec![1u8; 480 * BLOCK];
        t.push(0, Some(&packet), 480);
        // Следующий пакет пришёл через секунду после конца первого.
        t.push(1000 * MS + 10 * MS, Some(&packet), 480);
        assert_eq!(t.silence_samples, 48_000);
        // Конец потока совпадает с концом второго пакета.
        assert_eq!(t.end_time(), 1020 * MS);
    }

    #[test]
    fn idle_device_produces_silence() {
        let mut t = Timeline::new(0);
        t.fill_silence_until(500 * MS);
        assert_eq!(t.end_time(), 500 * MS);
        let out = frames(&mut t);
        assert_eq!(out.len(), 23);
        assert!(out.iter().all(|(_, f)| f.iter().all(|&b| b == 0)));
        // Повторный вызов на тот же момент ничего не добавляет.
        t.fill_silence_until(500 * MS);
        assert_eq!(t.end_time(), 500 * MS);
    }

    #[test]
    fn late_stream_drops_samples_to_catch_up() {
        let mut t = Timeline::new(0);
        let packet = vec![1u8; 4800 * BLOCK]; // 100 мс
        t.push(0, Some(&packet), 4800);
        // Устройство считает, что пакет начался на 50 мс раньше конца потока.
        t.push(50 * MS, Some(&packet), 4800);
        assert_eq!(t.dropped_samples, 2400);
        assert_eq!(t.end_time(), 150 * MS);
    }

    #[test]
    fn silent_packet_becomes_zeros() {
        let mut t = Timeline::new(0);
        t.push(0, None, 2048);
        let out = frames(&mut t);
        assert_eq!(out.len(), 2);
        assert!(out[0].1.iter().all(|&b| b == 0));
    }
}
