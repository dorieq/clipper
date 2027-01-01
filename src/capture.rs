//! Захват монитора через Windows Graphics Capture.

use windows::core::{Interface, Result};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem,
    GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, POINT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{MonitorFromPoint, HMONITOR, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

/// Устройство D3D11 на той видеокарте, к которой подключён монитор.
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub monitor: HMONITOR,
    pub adapter_name: String,
    /// Код производителя (0x10DE — NVIDIA, 0x1002 — AMD, 0x8086 — Intel).
    pub vendor_id: u32,
}

impl Gpu {
    /// `adapter_index` — принудительно взять другую видеокарту (для отладки).
    pub fn for_primary_monitor(adapter_index: Option<u32>) -> Result<Self> {
        unsafe {
            let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let adapter = match adapter_index {
                Some(i) => CreateDXGIFactory1::<IDXGIFactory1>()?.EnumAdapters1(i)?,
                None => adapter_for(monitor)?,
            };
            let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            let desc = adapter.GetDesc1()?;
            let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
            let adapter_name = String::from_utf16_lossy(&desc.Description[..len]);

            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device: ID3D11Device = device.unwrap();
            let context: ID3D11DeviceContext = context.unwrap();
            // Media Foundation обращается к устройству из своих потоков.
            let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);

            Ok(Self { device, context, monitor, adapter_name, vendor_id: desc.VendorId })
        }
    }
}

/// Ищет видеокарту, у которой среди выходов есть нужный монитор.
unsafe fn adapter_for(monitor: HMONITOR) -> Result<IDXGIAdapter1> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
    let mut i = 0;
    while let Ok(adapter) = factory.EnumAdapters1(i) {
        let mut j = 0;
        while let Ok(output) = adapter.EnumOutputs(j) {
            if output.GetDesc()?.Monitor == monitor {
                return Ok(adapter);
            }
            j += 1;
        }
        i += 1;
    }
    factory.EnumAdapters1(0)
}

pub struct Capture {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pub width: u32,
    pub height: u32,
}

impl Capture {
    /// Начинает захват; `wake` получает сигнал на каждый новый кадр.
    pub fn start(gpu: &Gpu, fps: u32, wake: impl Fn() + Send + 'static) -> Result<Self> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
            let item: GraphicsCaptureItem = interop.CreateForMonitor(gpu.monitor)?;
            let size = item.Size()?;

            let dxgi: IDXGIDevice = gpu.device.cast()?;
            let winrt_device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;

            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &winrt_device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                // С запасом: до трёх кадров держит кодер (см. `HwEncoder::submit`).
                5,
                size,
            )?;
            pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                wake();
                Ok(())
            }))?;

            let session = pool.CreateCaptureSession(&item)?;
            // Необязательные настройки: на старых сборках Windows их нет.
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetIsCursorCaptureEnabled(true);
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000_000 / fps as i64 });
            session.StartCapture()?;

            Ok(Self { pool, session, width: size.Width as u32, height: size.Height as u32 })
        }
    }

    pub fn try_next_frame(&self) -> Option<Direct3D11CaptureFrame> {
        self.pool.TryGetNextFrame().ok()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Текстура кадра в видеопамяти.
pub fn frame_texture(frame: &Direct3D11CaptureFrame) -> Result<ID3D11Texture2D> {
    unsafe {
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        access.GetInterface::<ID3D11Texture2D>()
    }
}
