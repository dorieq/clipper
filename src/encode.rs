//! Кодирование и запись MP4 через Media Foundation Sink Writer.
//!
//! Sink Writer сам ставит в цепочку видеопроцессор (BGRA -> NV12) и
//! аппаратный кодер; оба работают с текстурами на видеокарте.

use windows::core::{Interface, Result, GUID, HSTRING};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

use crate::capture::Gpu;

#[derive(Clone, Copy)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

pub struct Encoder {
    writer: IMFSinkWriter,
    allocator: IMFVideoSampleAllocatorEx,
    stream: u32,
    width: u32,
    height: u32,
    // Держит устройство для Media Foundation, пока идёт запись.
    _manager: IMFDXGIDeviceManager,
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub(crate) unsafe fn video_type(subtype: &GUID, width: u32, height: u32, fps: u32) -> Result<IMFMediaType> {
    let t = MFCreateMediaType()?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height))?;
    t.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    Ok(t)
}

impl Codec {
    pub(crate) fn subtype(self) -> GUID {
        match self {
            Codec::H264 => MFVideoFormat_H264,
            Codec::Hevc => MFVideoFormat_HEVC,
            Codec::Av1 => MFVideoFormat_AV1,
        }
    }
}

/// Аппаратные кодеры, зарегистрированные в системе для данного формата.
pub(crate) unsafe fn hardware_encoders(codec: Codec) -> Vec<IMFActivate> {
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec.subtype(),
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    if MFTEnumEx(
        MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
        None,
        Some(&out_info),
        &mut list,
        &mut count,
    )
    .is_err()
        || list.is_null()
    {
        return Vec::new();
    }
    let found = (0..count as usize).filter_map(|i| (*list.add(i)).take()).collect();
    CoTaskMemFree(Some(list as *const _));
    found
}

/// Есть ли у производителя видеокарты кодер, который реально создаётся.
/// Зарегистрированный кодер ещё не значит рабочий: драйвер может отказать.
fn vendor_encoder_works(vendor_id: u32, codec: Codec) -> bool {
    let wanted = format!("VEN_{vendor_id:04X}");
    unsafe {
        for activate in hardware_encoders(codec) {
            let vendor = read_string(&activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
            if vendor.as_deref() != Some(wanted.as_str()) {
                continue;
            }
            let created = activate.ActivateObject::<IMFTransform>().is_ok();
            let _ = activate.ShutdownObject();
            if created {
                return true;
            }
        }
    }
    false
}

impl Encoder {
    pub fn new(
        gpu: &Gpu,
        path: &str,
        width: u32,
        height: u32,
        out_size: (u32, u32),
        fps: u32,
        bitrate: u32,
        codec: Codec,
    ) -> Result<Self> {
        unsafe {
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(&gpu.device, token)?;

            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 4)?;
            let attrs = attrs.unwrap();
            // Аппаратное кодирование включаем, только если у видеокарты есть свой
            // рабочий кодер. Иначе Sink Writer подставит универсальный кодер
            // Windows на D3D12, а он на некоторых драйверах роняет процесс.
            let hardware = vendor_encoder_works(gpu.vendor_id, codec);
            if !hardware {
                eprintln!(
                    "внимание: у видеокарты «{}» нет рабочего аппаратного кодера, \
                     кодирование пойдёт на процессоре",
                    gpu.adapter_name
                );
            }
            attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hardware as u32)?;
            attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1)?;
            attrs.SetUINT32(&MF_LOW_LATENCY, 1)?;
            attrs.SetUnknown(&MF_SINK_WRITER_D3D_MANAGER, &manager)?;
            let writer = MFCreateSinkWriterFromURL(&HSTRING::from(path), None, &attrs)?;

            let out_type = video_type(&codec.subtype(), out_size.0, out_size.1, fps)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
            if matches!(codec, Codec::H264) {
                // По умолчанию кодер берёт Baseline, который сжимает заметно хуже.
                out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
            }
            let stream = writer.AddStream(&out_type)?;

            let in_type = video_type(&MFVideoFormat_ARGB32, width, height, fps)?;
            writer.SetInputMediaType(stream, &in_type, None)?;
            writer.BeginWriting()?;

            // Пул текстур: кодер работает асинхронно, поэтому каждому кадру
            // нужна своя текстура, которая вернётся в пул после кодирования.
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

            Ok(Self { writer, allocator, stream, width, height, _manager: manager })
        }
    }

    /// Какие преобразования Sink Writer поставил в цепочку.
    pub fn describe_transforms(&self) -> Vec<String> {
        let mut lines = Vec::new();
        unsafe {
            let Ok(ex) = self.writer.cast::<IMFSinkWriterEx>() else { return lines };
            for index in 0.. {
                let mut category = GUID::zeroed();
                let mut transform = None;
                if ex
                    .GetTransformForStream(self.stream, index, Some(&mut category), &mut transform)
                    .is_err()
                {
                    break;
                }
                let Some(transform) = transform else { break };
                let kind = if category == MFT_CATEGORY_VIDEO_ENCODER {
                    "кодер"
                } else if category == MFT_CATEGORY_VIDEO_PROCESSOR {
                    "видеопроцессор"
                } else {
                    "преобразование"
                };
                let (name, hardware) = match transform.GetAttributes() {
                    Ok(a) => (
                        read_string(&a, &MFT_FRIENDLY_NAME_Attribute),
                        read_string(&a, &MFT_ENUM_HARDWARE_URL_Attribute).is_some(),
                    ),
                    Err(_) => (None, false),
                };
                lines.push(format!(
                    "{kind}: {} ({})",
                    name.unwrap_or_else(|| "без имени".into()),
                    if hardware { "аппаратный" } else { "программный или встроенный" }
                ));
            }
        }
        lines
    }

    /// Копирует кадр в текстуру из пула и отдаёт кодеру.
    /// Возвращает `false`, если свободных текстур нет и кадр потерян.
    pub fn write_frame(
        &mut self,
        gpu: &Gpu,
        frame: &ID3D11Texture2D,
        time: i64,
        duration: i64,
    ) -> Result<bool> {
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
            let subresource = dxgi.GetSubresourceIndex()?;

            let region = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: self.width,
                bottom: self.height,
                back: 1,
            };
            gpu.context
                .CopySubresourceRegion(&target, subresource, 0, 0, 0, frame, 0, Some(&region));

            let length = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
            buffer.SetCurrentLength(length)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            self.writer.WriteSample(self.stream, &sample)?;
            Ok(true)
        }
    }

    pub fn finish(self) -> Result<()> {
        unsafe { self.writer.Finalize() }
    }
}

pub(crate) unsafe fn read_string(attrs: &IMFAttributes, key: &GUID) -> Option<String> {
    let len = attrs.GetStringLength(key).ok()? as usize;
    let mut buf = vec![0u16; len + 1];
    attrs.GetString(key, &mut buf, None).ok()?;
    Some(String::from_utf16_lossy(&buf[..len]))
}
