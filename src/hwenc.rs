//! Прямое управление аппаратным кодером (без Sink Writer).
//!
//! Кодер получает текстуры D3D11 и возвращает сжатые пакеты, которые
//! складываются в кольцевой буфер. Аппаратные кодеры в Media Foundation
//! асинхронные: они сами сообщают событиями, когда готовы принять кадр
//! и когда готов пакет.

use std::any::Any;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;

use windows::core::{Interface, Result, GUID};
use windows::Win32::Foundation::{E_FAIL, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};

use crate::capture::Gpu;
use crate::encode::{hardware_encoders, read_string, video_type, Codec};
use crate::ring::Ring;

pub struct HwEncoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    allocator: IMFVideoSampleAllocatorEx,
    /// Кодер читает текстуру захвата напрямую, без копии в свою текстуру.
    /// Копия целого кадра 60 раз в секунду отнимала у игры около 2% FPS.
    direct: bool,
    /// Кадры, отданные напрямую: пакет для кодера и владелец текстуры. Пока
    /// владелец жив, Windows не перезапишет текстуру следующим кадром.
    held: VecDeque<(IMFSample, Box<dyn Any>)>,
    codec: Codec,
    width: u32,
    height: u32,
    /// Сколько кадров кодер сейчас готов принять.
    wants_input: u32,
    /// Кодер сам выделяет выходные буферы.
    provides_samples: bool,
    pub name: String,
    /// Заголовок потока (SPS/PPS), нужен при записи MP4.
    pub sequence_header: Vec<u8>,
    pub packets: u64,
    pub bytes: u64,
    pub keyframes: u64,
    /// Пакеты, которые не влезли в буфер целиком.
    pub oversized: u64,
    _activate: IMFActivate,
    _manager: IMFDXGIDeviceManager,
}

fn err(text: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, text)
}

/// Сколько кадров захвата кодер может удерживать одновременно.
const MAX_HELD: usize = 3;

/// `true`, если на пакет больше никто не ссылается, то есть кодер его отпустил.
fn sole_owner(sample: &IMFSample) -> bool {
    unsafe {
        let raw = sample.as_raw();
        let vtable = *(raw as *mut *const windows::core::IUnknown_Vtbl);
        ((*vtable).AddRef)(raw);
        ((*vtable).Release)(raw) == 1
    }
}

fn variant_u32(value: u32) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = std::ops::DerefMut::deref_mut(&mut v.Anonymous.Anonymous);
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    v
}

fn variant_bool(value: bool) -> VARIANT {
    let mut v = VARIANT::default();
    unsafe {
        let inner = std::ops::DerefMut::deref_mut(&mut v.Anonymous.Anonymous);
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_BOOL(if value { -1 } else { 0 });
    }
    v
}

unsafe fn set_option(api: &ICodecAPI, key: &GUID, value: VARIANT, what: &str) {
    if let Err(e) = api.SetValue(key, &value) {
        eprintln!("  настройка кодера «{what}» не принята: {e}");
    }
}

impl HwEncoder {
    pub fn new(
        gpu: &Gpu,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
        codec: Codec,
        keyframe_secs: u32,
    ) -> Result<Self> {
        unsafe {
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(&gpu.device, token)?;

            // Кодер производителя той же видеокарты, на которой идёт захват.
            let wanted = format!("VEN_{:04X}", gpu.vendor_id);
            let mut found = None;
            for activate in hardware_encoders(codec) {
                let vendor = read_string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
                if vendor.as_deref() != Some(wanted.as_str()) {
                    continue;
                }
                match activate.ActivateObject::<IMFTransform>() {
                    Ok(transform) => {
                        found = Some((activate, transform));
                        break;
                    }
                    Err(_) => {
                        let _ = activate.ShutdownObject();
                    }
                }
            }
            let (activate, transform) = found.ok_or_else(|| {
                err("у этой видеокарты нет рабочего аппаратного кодера; режим буфера без него не работает")
            })?;
            let name = read_string(&activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default();

            let attrs = transform.GetAttributes()?;
            attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            if let Ok(api) = transform.cast::<ICodecAPI>() {
                // Без B-кадров: пакеты выходят в порядке показа и без задержки.
                // Кодер NVIDIA эту настройку отклоняет, но B-кадров и так не делает.
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &variant_u32(0));
                set_option(&api, &CODECAPI_AVLowLatencyMode, variant_bool(true), "малая задержка");
                // Ключевой кадр каждые N секунд: с него начинается сохранённый клип.
                set_option(
                    &api,
                    &CODECAPI_AVEncMPVGOPSize,
                    variant_u32(fps * keyframe_secs),
                    "интервал ключевых кадров",
                );
                // Это среднее, а не потолок: на очень сложной картинке кодер NVIDIA
                // выдаёт в разы больше, и режимы с потолком (CBR, VBR с пиком) этого
                // не меняют. Тогда в буфер помещается меньше секунд — см. сообщение
                // о переполнении при сохранении клипа.
                set_option(&api, &CODECAPI_AVEncCommonMeanBitRate, variant_u32(bitrate), "битрейт");
            }

            let out_type = video_type(&codec.subtype(), width, height, fps)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            if matches!(codec, Codec::H264) {
                out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            }
            transform.SetOutputType(0, &out_type, 0)?;

            // Кадры захвата приходят в BGRA. Если кодер такой вход не берёт,
            // нужен отдельный преобразователь цвета — его пока нет.
            let in_type = video_type(&MFVideoFormat_ARGB32, width, height, fps)?;
            transform.SetInputType(0, &in_type, 0).map_err(|e| {
                err(&format!("кодер «{name}» не принимает кадры BGRA напрямую ({e})"))
            })?;

            let info = transform.GetOutputStreamInfo(0)?;
            let provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32
                != 0;

            let mut allocator: Option<IMFVideoSampleAllocatorEx> = None;
            MFCreateVideoSampleAllocatorEx(
                &IMFVideoSampleAllocatorEx::IID,
                &mut allocator as *mut _ as *mut _,
            )?;
            let allocator = allocator.unwrap();
            allocator.SetDirectXManager(&manager)?;
            let mut alloc_attrs = None;
            MFCreateAttributes(&mut alloc_attrs, 1)?;
            let alloc_attrs = alloc_attrs.unwrap();
            alloc_attrs.SetUINT32(
                &MF_SA_D3D11_BINDFLAGS,
                (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            )?;
            allocator.InitializeSampleAllocatorEx(2, 8, &alloc_attrs, &in_type)?;

            let events: IMFMediaEventGenerator = transform.cast()?;
            transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let mut this = Self {
                transform,
                events,
                allocator,
                // Переменная окружения CLIPPER_COPY возвращает путь через копию (для сравнения).
            direct: std::env::var("CLIPPER_COPY").is_err(),
                held: VecDeque::new(),
                codec,
                width,
                height,
                wants_input: 0,
                provides_samples,
                name,
                sequence_header: Vec::new(),
                packets: 0,
                bytes: 0,
                keyframes: 0,
                oversized: 0,
                _activate: activate,
                _manager: manager,
            };
            this.read_sequence_header();
            Ok(this)
        }
    }

    unsafe fn read_sequence_header(&mut self) {
        if let Ok(t) = self.transform.GetOutputCurrentType(0) {
            if let Ok(size) = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) {
                let mut blob = vec![0u8; size as usize];
                if t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, None).is_ok() && !blob.is_empty() {
                    self.sequence_header = blob;
                }
            }
        }
    }

    /// Разбирает накопившиеся события кодера; готовые пакеты кладёт в буфер.
    pub fn poll(&mut self, ring: &mut Ring) -> Result<()> {
        unsafe {
            loop {
                let event = match self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) {
                    Ok(e) => e,
                    Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                    Err(e) => return Err(e),
                };
                let kind = event.GetType()?;
                if kind == METransformNeedInput.0 as u32 {
                    self.wants_input += 1;
                } else if kind == METransformHaveOutput.0 as u32 {
                    self.take_output(ring)?;
                }
            }
        }
    }

    /// Отпускает кадры, которые кодер уже прочитал.
    fn release_finished(&mut self) {
        // Два последних держим в любом случае: кодер мог взять текстуру и
        // отпустить пакет раньше, чем закончил её читать.
        while self.held.len() > 2 && sole_owner(&self.held[0].0) {
            self.held.pop_front();
        }
    }

    unsafe fn submit_direct(&mut self, frame: &ID3D11Texture2D, time: i64, duration: i64) -> Result<IMFSample> {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, frame, 0, false)?;
        let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
        buffer.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(time)?;
        sample.SetSampleDuration(duration)?;
        self.transform.ProcessInput(0, &sample, 0)?;
        Ok(sample)
    }

    /// Отдаёт кадр кодеру. `owner` — то, что удерживает текстуру кадра от
    /// перезаписи (кадр захвата); с ним кодер читает текстуру напрямую,
    /// без него или при занятых кадрах — копию в текстуре из своего пула.
    /// Возвращает `false`, если кадр пришлось пропустить.
    pub fn submit(
        &mut self,
        gpu: &Gpu,
        frame: &ID3D11Texture2D,
        time: i64,
        duration: i64,
        owner: Option<Box<dyn Any>>,
    ) -> Result<bool> {
        if self.wants_input == 0 {
            return Ok(false);
        }
        self.release_finished();
        if let (true, true, Some(owner)) = (self.direct, self.held.len() < MAX_HELD, owner) {
            match unsafe { self.submit_direct(frame, time, duration) } {
                Ok(sample) => {
                    self.held.push_back((sample, owner));
                    self.wants_input -= 1;
                    return Ok(true);
                }
                Err(e) => {
                    // Не всякий кодер берёт чужую текстуру: дальше работаем с копией.
                    eprintln!("кодер не принял текстуру захвата напрямую ({e}); перехожу на копирование");
                    self.direct = false;
                }
            }
        }
        unsafe {
            let sample = match self.allocator.AllocateSample() {
                Ok(s) => s,
                Err(e) if e.code() == MF_E_SAMPLEALLOCATOR_EMPTY => return Ok(false),
                Err(e) => return Err(e),
            };
            let buffer = sample.GetBufferByIndex(0)?;
            let dxgi: IMFDXGIBuffer = buffer.cast()?;
            let mut target: Option<ID3D11Texture2D> = None;
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut target as *mut _ as *mut _)?;
            let target = target.unwrap();
            let region = D3D11_BOX { left: 0, top: 0, front: 0, right: self.width, bottom: self.height, back: 1 };
            gpu.context.CopySubresourceRegion(
                &target,
                dxgi.GetSubresourceIndex()?,
                0,
                0,
                0,
                frame,
                0,
                Some(&region),
            );
            let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(length)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;

            self.transform.ProcessInput(0, &sample, 0)?;
            self.wants_input -= 1;
            Ok(true)
        }
    }

    unsafe fn take_output(&mut self, ring: &mut Ring) -> Result<()> {
        let mut output = [MFT_OUTPUT_DATA_BUFFER::default()];
        if !self.provides_samples {
            let info = self.transform.GetOutputStreamInfo(0)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?)?;
            output[0].pSample = ManuallyDrop::new(Some(sample));
        }
        let mut status = 0u32;
        let result = self.transform.ProcessOutput(0, &mut output, &mut status);
        let sample = ManuallyDrop::take(&mut output[0].pSample);
        drop(ManuallyDrop::take(&mut output[0].pEvents));

        match result {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                // Кодер уточнил выходной формат: принимаем его вариант.
                let t = self.transform.GetOutputAvailableType(0, 0)?;
                self.transform.SetOutputType(0, &t, 0)?;
                self.read_sequence_header();
                return Ok(());
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
            Err(e) => return Err(e),
        }
        let Some(sample) = sample else { return Ok(()) };

        let time = sample.GetSampleTime().unwrap_or(0);
        let duration = sample.GetSampleDuration().unwrap_or(0);
        let marked_key = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
        let buffer = sample.ConvertToContiguousBuffer()?;
        let mut ptr = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let bytes = std::slice::from_raw_parts(ptr, len as usize);

        let key = marked_key || starts_with_keyframe(self.codec, bytes);
        if key && self.sequence_header.is_empty() {
            self.sequence_header = parameter_sets(self.codec, bytes).to_vec();
        }
        if ring.push(bytes, time, duration, key) {
            self.packets += 1;
            self.bytes += len as u64;
            self.keyframes += key as u64;
        } else {
            self.oversized += 1;
        }
        buffer.Unlock()?;
        if self.sequence_header.is_empty() {
            self.read_sequence_header();
        }
        Ok(())
    }
}

impl Drop for HwEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.allocator.UninitializeSampleAllocator();
            let _ = self._activate.ShutdownObject();
        }
    }
}

/// Перебирает блоки потока (NAL), разделённые кодами 00 00 01.
/// Возвращает пары (смещение начала разделителя, тип блока).
fn nal_units(codec: Codec, data: &[u8]) -> impl Iterator<Item = (usize, u8)> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        while i + 3 < data.len() {
            if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
                let header = data[i + 3];
                // Разделитель бывает и четырёхбайтовым: 00 00 00 01.
                let start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
                i += 3;
                let kind = match codec {
                    Codec::H264 => header & 0x1f,
                    Codec::Hevc => (header >> 1) & 0x3f,
                    Codec::Av1 => return None, // у AV1 другое устройство потока
                };
                return Some((start, kind));
            }
            i += 1;
        }
        None
    })
}

fn is_slice(codec: Codec, kind: u8) -> bool {
    match codec {
        Codec::H264 => (1..=5).contains(&kind),
        Codec::Hevc => kind < 32,
        Codec::Av1 => false,
    }
}

/// Начинается ли пакет с кадра, с которого можно начать воспроизведение.
pub fn starts_with_keyframe(codec: Codec, data: &[u8]) -> bool {
    nal_units(codec, data)
        .find(|&(_, kind)| is_slice(codec, kind))
        .is_some_and(|(_, kind)| match codec {
            Codec::H264 => kind == 5,
            Codec::Hevc => (16..=21).contains(&kind),
            Codec::Av1 => false,
        })
}

/// Заголовки потока (VPS/SPS/PPS), стоящие в пакете перед первым кадром.
pub fn parameter_sets(codec: Codec, data: &[u8]) -> &[u8] {
    let is_parameter_set = |kind: u8| match codec {
        Codec::H264 => kind == 7 || kind == 8,
        Codec::Hevc => (32..=34).contains(&kind),
        Codec::Av1 => false,
    };
    let mut start = None;
    for (offset, kind) in nal_units(codec, data) {
        if is_parameter_set(kind) {
            start.get_or_insert(offset);
        } else if let Some(s) = start {
            return &data[s..offset];
        }
    }
    &[]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn h264_keyframe_and_parameter_sets() {
        // Разделитель кадра (9), SPS (7), PPS (8), ключевой кадр (5).
        let key = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 9, 9];
        assert!(starts_with_keyframe(Codec::H264, &key));
        assert_eq!(parameter_sets(Codec::H264, &key), &[0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]);
        let plain = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x41, 9, 9];
        assert!(!starts_with_keyframe(Codec::H264, &plain));
        assert!(parameter_sets(Codec::H264, &plain).is_empty());
    }

    #[test]
    fn hevc_keyframe_and_parameter_sets() {
        // VPS (32), SPS (33), PPS (34), ключевой кадр IDR_W_RADL (19).
        let key = [0, 0, 0, 1, 0x40, 1, 7, 0, 0, 0, 1, 0x42, 1, 8, 0, 0, 0, 1, 0x44, 1, 9, 0, 0, 1, 0x26, 1, 5];
        assert!(starts_with_keyframe(Codec::Hevc, &key));
        assert_eq!(parameter_sets(Codec::Hevc, &key).len(), 21);
        let plain = [0, 0, 0, 1, 0x02, 1, 5];
        assert!(!starts_with_keyframe(Codec::Hevc, &plain));
    }
}
