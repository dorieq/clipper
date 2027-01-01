//! Отладка: перебирает аппаратные кодеры и по шагам запускает каждый напрямую,
//! без Sink Writer. Показывает, на каком вызове кодер отказывает.

use windows::core::{Interface, Result};
use windows::Win32::Media::MediaFoundation::*;

use crate::capture::Gpu;
use crate::encode::{hardware_encoders, read_string, video_type, Codec};

pub fn run(gpu: &Gpu, codec: Codec, w: u32, h: u32, fps: u32) -> Result<()> {
    unsafe {
        let mut token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager: IMFDXGIDeviceManager = manager.unwrap();
        manager.ResetDevice(&gpu.device, token)?;

        let encoders = hardware_encoders(codec);
        println!("аппаратных кодеров в системе: {}", encoders.len());
        for activate in &encoders {
            let name = read_string(activate, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_default();
            let vendor =
                read_string(activate, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).unwrap_or_default();
            println!("- {name} ({vendor})");
            let report = |step: &str, result: Result<()>| match result {
                Ok(()) => println!("    ок:    {step}"),
                Err(e) => println!("    отказ: {step}: {e}"),
            };

            let transform: IMFTransform = match activate.ActivateObject() {
                Ok(t) => t,
                Err(e) => {
                    println!("    отказ: создание: {e}");
                    continue;
                }
            };
            println!("    ок:    создание");
            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            report(
                "устройство D3D11 выбранной видеокарты",
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize),
            );
            let out_type = video_type(&codec.subtype(), w, h, fps)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, 20_000_000)?;
            report("выходной формат", transform.SetOutputType(0, &out_type, 0));
            let in_type = video_type(&MFVideoFormat_NV12, w, h, fps)?;
            report("входной формат NV12", transform.SetInputType(0, &in_type, 0));
            let _ = activate.ShutdownObject();
        }
    }
    Ok(())
}
