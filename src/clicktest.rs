//! Отладка: проигрывает тихие щелчки и печатает, в какие моменты общих часов
//! каждый из них прозвучал. Сравнив эти моменты с положением щелчков в
//! сохранённом клипе, можно измерить сдвиг звука.

use std::time::Duration;

use windows::core::Result;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioClient, IAudioClock, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};

use crate::audio::RATE;

/// Щелчков `count`, раз в секунду; `level` — громкость от 0 до 1.
pub fn run(count: u32, level: f32) -> Result<()> {
    // Первые 0,5 с тишины, затем щелчок (10 мс, 1 кГц) в начале каждой секунды.
    let lead = RATE as usize / 2;
    let total = lead + count as usize * RATE as usize;
    let mut pcm = vec![0i16; total * 2];
    let click = RATE as usize / 100;
    for k in 0..count as usize {
        for i in 0..click {
            let phase = i as f32 / RATE as f32 * 1000.0 * std::f32::consts::TAU;
            let value = (phase.sin() * level * i16::MAX as f32) as i16;
            let at = lead + k * RATE as usize + i;
            pcm[at * 2] = value;
            pcm[at * 2 + 1] = value;
        }
    }

    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let format = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            5_000_000,
            0,
            &format,
            None,
        )?;
        let render: IAudioRenderClient = client.GetService()?;
        let clock: IAudioClock = client.GetService()?;
        let frequency = clock.GetFrequency()? as f64;
        let capacity = client.GetBufferSize()? as usize;
        println!(
            "заявленная задержка устройства вывода: {:.1} мс",
            client.GetStreamLatency().unwrap_or(0) as f64 / 1e4
        );

        let mut written = 0usize;
        let mut started = false;
        // Момент общих часов, когда прозвучал отсчёт номер ноль (по разным замерам).
        let mut origins: Vec<f64> = Vec::new();
        loop {
            let free = capacity - client.GetCurrentPadding()? as usize;
            let chunk = free.min(total - written);
            if chunk > 0 {
                let target = render.GetBuffer(chunk as u32)?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr().add(written * 2) as *const u8, target, chunk * 4);
                render.ReleaseBuffer(chunk as u32, 0)?;
                written += chunk;
            }
            if !started {
                client.Start()?;
                started = true;
            }
            let (mut position, mut qpc) = (0u64, 0u64);
            clock.GetPosition(&mut position, Some(&mut qpc))?;
            let played = position as f64 / frequency; // секунд уже прозвучало
            if position > 0 {
                origins.push(qpc as f64 - played * 1e7);
            }
            if written == total && played >= total as f64 / RATE as f64 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        client.Stop()?;

        // Медиана: отдельные замеры дрожат на доли миллисекунды.
        origins.sort_by(|a, b| a.total_cmp(b));
        let origin = origins[origins.len() / 2];
        let spread = (origins[origins.len() * 9 / 10] - origins[origins.len() / 10]) / 1e4;
        println!("замеров {}, разброс {:.2} мс", origins.len(), spread);
        for k in 0..count as usize {
            let at = origin + (lead + k * RATE as usize) as f64 / RATE as f64 * 1e7;
            println!("CLICK {}", at as i64);
        }
    }
    Ok(())
}
