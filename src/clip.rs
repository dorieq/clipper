//! Запись клипа из кольцевых буферов в MP4.
//!
//! Пакеты уже сжаты, поэтому Sink Writer здесь работает только упаковщиком:
//! входной формат каждой дорожки совпадает с выходным, перекодирования нет.

use windows::core::{Result, HSTRING};
use windows::Win32::Media::MediaFoundation::*;

use crate::encode::{video_type, Codec};
use crate::ring::{Clip, ClipPacket};

/// Всё, что нужно знать о видеопотоке, чтобы описать его в файле.
#[derive(Clone)]
pub struct ClipFormat {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub sequence_header: Vec<u8>,
}

/// Звуковая дорожка клипа: формат AAC от кодера и пакеты.
pub struct AudioClip {
    pub media_type: Vec<u8>,
    pub clip: Clip,
}

unsafe fn sample(clip: &Clip, packet: &ClipPacket, time: i64, duration: i64) -> Result<IMFSample> {
    let buffer = MFCreateMemoryBuffer(packet.len as u32)?;
    let mut ptr = std::ptr::null_mut();
    buffer.Lock(&mut ptr, None, None)?;
    std::ptr::copy_nonoverlapping(clip.data.as_ptr().add(packet.offset), ptr, packet.len);
    buffer.Unlock()?;
    buffer.SetCurrentLength(packet.len as u32)?;

    let sample = MFCreateSample()?;
    sample.AddBuffer(&buffer)?;
    sample.SetSampleTime(time)?;
    sample.SetSampleDuration(duration.max(1))?;
    if packet.key {
        sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
    }
    Ok(sample)
}

/// Время видеокадров внутри клипа, который занимает промежуток `start..end`.
///
/// Кадры старше начала (бывает, когда экран долго не менялся) сдвигаются к
/// началу с шагом в миллисекунду: декодеру они нужны, а зрителю — нет.
/// Последний кадр длится до конца клипа. Возвращает пары (время, длительность).
pub fn video_times(times: &[i64], start: i64, end: i64) -> Vec<(i64, i64)> {
    let mut placed: Vec<i64> = Vec::with_capacity(times.len());
    for &t in times {
        let wanted = t.max(start) - start;
        let at_least = placed.last().map_or(0, |&p| p + 10_000);
        placed.push(wanted.max(at_least));
    }
    (0..placed.len())
        .map(|i| {
            let next = placed.get(i + 1).copied().unwrap_or(end - start);
            (placed[i], (next - placed[i]).max(1))
        })
        .collect()
}

/// Записывает клип за промежуток `start..end` общих часов.
/// Возвращает его длительность в секундах.
pub fn write(
    path: &str,
    format: &ClipFormat,
    video: &Clip,
    audio: &[AudioClip],
    start: i64,
    end: i64,
) -> Result<f64> {
    unsafe {
        let video_format = video_type(&format.codec.subtype(), format.width, format.height, format.fps)?;
        video_format.SetUINT32(&MF_MT_AVG_BITRATE, format.bitrate)?;
        if !format.sequence_header.is_empty() {
            video_format.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &format.sequence_header)?;
        }

        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1)?;
        let attrs = attrs.unwrap();
        attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
        let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;
        let video_stream = writer.AddStream(&video_format)?;
        writer.SetInputMediaType(video_stream, &video_format, None)?;

        let mut audio_streams = Vec::new();
        for track in audio {
            let audio_format = MFCreateMediaType()?;
            MFInitAttributesFromBlob(&audio_format, &track.media_type)?;
            let stream = writer.AddStream(&audio_format)?;
            writer.SetInputMediaType(stream, &audio_format, None)?;
            audio_streams.push(stream);
        }
        writer.BeginWriting()?;

        let raw_times: Vec<i64> = video.packets.iter().map(|p| p.time).collect();
        let times = video_times(&raw_times, start, end);

        // Пакеты всех дорожек пишутся вперемешку, в порядке времени.
        let mut order: Vec<(i64, usize, usize)> = Vec::new(); // (время, дорожка, номер пакета)
        order.extend(times.iter().enumerate().map(|(i, t)| (t.0, 0, i)));
        for (track, a) in audio.iter().enumerate() {
            order.extend(a.clip.packets.iter().enumerate().map(|(i, p)| (p.time - start, track + 1, i)));
        }
        order.sort();

        for (time, track, i) in order {
            if track == 0 {
                writer.WriteSample(video_stream, &sample(video, &video.packets[i], time, times[i].1)?)?;
            } else {
                let clip = &audio[track - 1].clip;
                let packet = &clip.packets[i];
                writer.WriteSample(audio_streams[track - 1], &sample(clip, packet, time, packet.duration)?)?;
            }
        }
        writer.Finalize()?;
        Ok((end - start) as f64 / 10_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: i64 = 10_000_000;

    #[test]
    fn moving_picture_keeps_real_spacing() {
        // Кадры идут с начала клипа; последний длится до его конца.
        let t = video_times(&[100 * SEC, 101 * SEC, 103 * SEC], 100 * SEC, 110 * SEC);
        assert_eq!(t, vec![(0, SEC), (SEC, 2 * SEC), (3 * SEC, 7 * SEC)]);
    }

    #[test]
    fn frames_older_than_start_are_packed_at_the_beginning() {
        // Экран замер давно: два старых кадра, потом один свежий.
        let t = video_times(&[10 * SEC, 20 * SEC, 105 * SEC], 100 * SEC, 110 * SEC);
        assert_eq!(t[0], (0, 10_000));
        assert_eq!(t[1].0, 10_000);
        assert_eq!(t[2], (5 * SEC, 5 * SEC));
        // Вместе кадры занимают клип целиком.
        assert_eq!(t.iter().map(|x| x.1).sum::<i64>(), 10 * SEC);
    }
}
