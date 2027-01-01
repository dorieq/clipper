//! Обрезка готового клипа без перекодирования.
//!
//! Сжатые пакеты читаются из исходного MP4 и переписываются в новый файл как
//! есть, поэтому качество не теряется и работа занимает доли секунды. Цена —
//! начало куска может стоять только на ключевом кадре.

use windows::core::{Result, GUID, HSTRING};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Variant::VT_I8;

// Значения из mfreadwrite.h: в крейте они знаковые, а функции ждут u32.
const ALL_STREAMS: u32 = 0xFFFF_FFFE;
const ANY_STREAM: u32 = 0xFFFF_FFFE;
const END_OF_STREAM: u32 = 0x2;

/// Что нужно знать о клипе для обрезки. Времена — в единицах 100 нс.
pub struct Scan {
    pub duration: i64,
    /// Времена ключевых кадров по возрастанию.
    pub keyframes: Vec<i64>,
}

impl Scan {
    /// Ключевой кадр, с которого начнётся кусок, если просить начало в `time`.
    pub fn keyframe_at(&self, time: i64) -> i64 {
        keyframe_at(&self.keyframes, time)
    }
}

/// Последний ключевой кадр не позже `time` (или первый, если таких нет).
pub fn keyframe_at(keyframes: &[i64], time: i64) -> i64 {
    let after = keyframes.partition_point(|&k| k <= time);
    keyframes.get(after.saturating_sub(1)).copied().unwrap_or(0)
}

/// Время в виде «м:сс.д».
pub fn clock(time: i64) -> String {
    let tenths = (time.max(0) + 500_000) / 1_000_000;
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

pub fn position(time: i64) -> PROPVARIANT {
    let mut value = PROPVARIANT::default();
    unsafe {
        let inner = std::ops::DerefMut::deref_mut(&mut value.Anonymous.Anonymous);
        inner.vt = VT_I8;
        inner.Anonymous.hVal = time;
    }
    value
}

pub fn position_value(value: &PROPVARIANT) -> i64 {
    unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt == VT_I8 {
            inner.Anonymous.hVal
        } else {
            0
        }
    }
}

struct Source {
    reader: IMFSourceReader,
    /// Форматы дорожек в порядке их номеров в файле.
    types: Vec<IMFMediaType>,
    video: u32,
}

unsafe fn open(path: &str) -> Result<Source> {
    let reader = MFCreateSourceReaderFromURL(&HSTRING::from(path), None)?;
    let mut types = Vec::new();
    let mut video = None;
    // Родной формат дорожки: кадры приходят сжатыми, декодер не подключается.
    while let Ok(media_type) = reader.GetNativeMediaType(types.len() as u32, 0) {
        if media_type.GetGUID(&MF_MT_MAJOR_TYPE)? == MFMediaType_Video && video.is_none() {
            video = Some(types.len() as u32);
        }
        types.push(media_type);
    }
    let video = video.ok_or_else(|| windows::core::Error::from(MF_E_INVALIDMEDIATYPE))?;
    Ok(Source { reader, types, video })
}

/// Читает один пакет. `None` — дорожка закончилась.
unsafe fn read(reader: &IMFSourceReader, stream: u32) -> Result<Option<(u32, i64, IMFSample)>> {
    loop {
        let (mut actual, mut flags, mut time, mut sample) = (0u32, 0u32, 0i64, None);
        reader.ReadSample(stream, 0, Some(&mut actual), Some(&mut flags), Some(&mut time), Some(&mut sample))?;
        match sample {
            Some(sample) => return Ok(Some((actual, time, sample))),
            None if flags & END_OF_STREAM != 0 => return Ok(None),
            None => continue, // служебное событие без данных
        }
    }
}

/// Находит длину клипа и все ключевые кадры.
pub fn scan(path: &str) -> Result<Scan> {
    unsafe {
        let source = open(path)?;
        source.reader.SetStreamSelection(ALL_STREAMS, false)?;
        source.reader.SetStreamSelection(source.video, true)?;
        let mut found = Scan { duration: 0, keyframes: Vec::new() };
        while let Some((_, time, sample)) = read(&source.reader, source.video)? {
            if sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 {
                found.keyframes.push(time);
            }
            found.duration = found.duration.max(time + sample.GetSampleDuration().unwrap_or(0));
        }
        Ok(found)
    }
}

/// Записывает в `target` кусок клипа `source` между `from` и `to`.
/// Начало сдвигается назад до ближайшего ключевого кадра.
/// Возвращает настоящие начало и конец куска во времени исходного клипа.
pub fn cut(source_path: &str, target: &str, from: i64, to: i64) -> Result<(i64, i64)> {
    unsafe {
        let found = scan(source_path)?;
        let start = found.keyframe_at(from.max(0));
        let end = to.min(found.duration);
        if end <= start {
            return Err(windows::core::Error::from(MF_E_INVALIDREQUEST));
        }

        let source = open(source_path)?;
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(target), None, &attrs)?;
        for media_type in &source.types {
            // Вход равен выходу: пакеты упаковываются без кодера.
            let stream = writer.AddStream(media_type)?;
            writer.SetInputMediaType(stream, media_type, None)?;
        }
        writer.BeginWriting()?;

        source.reader.SetStreamSelection(ALL_STREAMS, true)?;
        source.reader.SetCurrentPosition(&GUID::zeroed(), &position(start))?;
        let mut open_streams = source.types.len();
        let mut finished = vec![false; source.types.len()];
        while open_streams > 0 {
            let Some((stream, time, sample)) = read(&source.reader, ANY_STREAM)? else { break };
            let stream = stream as usize;
            if stream >= finished.len() || finished[stream] {
                continue;
            }
            if time >= end {
                // Эта дорожка дошла до конца куска; остальные ещё могут отставать.
                finished[stream] = true;
                open_streams -= 1;
                source.reader.SetStreamSelection(stream as u32, false)?;
                continue;
            }
            if time < start {
                continue; // звук перед ключевым кадром, с которого начинается кусок
            }
            sample.SetSampleTime(time - start)?;
            // У звука время декодирования в файле отсчитано от начала дорожки, а не
            // клипа; с ним упаковщик теряет пакеты. Без B-кадров оно и не нужно.
            let _ = sample.DeleteItem(&MFSampleExtension_DecodeTimestamp);
            writer.WriteSample(stream as u32, &sample)?;
        }
        writer.Finalize()?;
        Ok((start, end))
    }
}

/// Свободное имя для обрезанного клипа рядом с исходным: `имя_trim.mp4`.
pub fn target_path(source: &str) -> String {
    let stem = source.strip_suffix(".mp4").or_else(|| source.strip_suffix(".MP4")).unwrap_or(source);
    let mut path = format!("{stem}_trim.mp4");
    let mut n = 2;
    while std::path::Path::new(&path).exists() {
        path = format!("{stem}_trim{n}.mp4");
        n += 1;
    }
    path
}

/// Самый свежий клип в папке.
pub fn newest_clip(dir: &str) -> Option<String> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("mp4")))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max_by_key(|(time, _)| *time)
        .map(|(_, path)| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_snaps_back_to_keyframe() {
        let keys = [0, 20_000_000, 40_000_000];
        assert_eq!(keyframe_at(&keys, 0), 0);
        assert_eq!(keyframe_at(&keys, 19_999_999), 0);
        assert_eq!(keyframe_at(&keys, 20_000_000), 20_000_000);
        assert_eq!(keyframe_at(&keys, 35_000_000), 20_000_000);
        assert_eq!(keyframe_at(&keys, 99_000_000), 40_000_000);
        // Клип, который начинается не с нуля: раньше первого ключевого кадра начать нельзя.
        assert_eq!(keyframe_at(&[5_000_000, 25_000_000], 1_000_000), 5_000_000);
        assert_eq!(keyframe_at(&[], 1_000_000), 0);
    }

    #[test]
    fn clock_text() {
        assert_eq!(clock(0), "0:00.0");
        assert_eq!(clock(125_000_000), "0:12.5");
        assert_eq!(clock(754_400_000), "1:15.4");
        assert_eq!(clock(599_600_000), "1:00.0");
    }
}
