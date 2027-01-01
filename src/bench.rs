//! Отладочная нагрузка на видеокарту (`clipper --bench-load СЕКУНД`).
//!
//! Окно во весь экран без рамки, которое рисует тяжёлую картинку без
//! ограничения частоты, как игра, и считает свои кадры. Запуская его с
//! записью и без неё, можно измерить, сколько FPS запись отнимает у игры.

use windows::core::{s, w, Interface, Result, PCSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::audio::now;
use crate::capture::Gpu;

const SHADER: &str = r#"
cbuffer Params : register(b0) { float time; uint steps; uint frame; uint width; }
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
float4 ps(float4 pos : SV_Position) : SV_Target {
    // Верхняя полоска — счётчик кадров: белый столбик сдвигается на 16 точек
    // с каждым кадром. По нему в записи виден порядок кадров.
    if (pos.y < 32) {
        float bar = (frame * 16) % width + 8;
        return abs(pos.x - bar) < 8 ? float4(1, 1, 1, 1) : float4(0, 0, 0, 1);
    }
    float2 uv = pos.xy * 0.002;
    float3 color = 0;
    for (uint i = 0; i < steps; i++) {
        uv = float2(sin(uv.y * 1.7 + time + i), cos(uv.x * 1.3 - time)) * 1.1 + uv * 0.5;
        color += float3(uv, uv.x * uv.y) * 0.02;
    }
    return float4(sin(color) * 0.5 + 0.5, 1);
}
"#;

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(window, message, wparam, lparam)
}

unsafe fn compile(entry: PCSTR, target: PCSTR) -> Result<Vec<u8>> {
    let mut code: Option<ID3DBlob> = None;
    D3DCompile(SHADER.as_ptr() as *const _, SHADER.len(), None, None, None, entry, target, 0, 0, &mut code, None)?;
    let code = code.unwrap();
    Ok(std::slice::from_raw_parts(code.GetBufferPointer() as *const u8, code.GetBufferSize()).to_vec())
}

/// `steps` — тяжесть картинки: сколько шагов расчёта на каждую точку экрана.
pub fn run(gpu: &Gpu, seconds: u64, steps: u32) -> Result<()> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: w!("clipper-bench"),
            ..Default::default()
        });
        let (width, height) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("clipper-bench"),
            w!("clipper: нагрузка"),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            width,
            height,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);

        let factory: IDXGIFactory2 = gpu.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetParent()?;
        let swap_chain = factory.CreateSwapChainForHwnd(
            &gpu.device,
            window,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: width as u32,
                Height: height as u32,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                // Без привязки к частоте монитора, как у игры с выключенной синхронизацией.
                Flags: DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32,
                ..Default::default()
            },
            None,
            None,
        )?;
        let back_buffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
        let mut target = None;
        gpu.device.CreateRenderTargetView(&back_buffer, None, Some(&mut target))?;

        let (mut vertex, mut pixel, mut params) = (None, None, None);
        gpu.device.CreateVertexShader(&compile(s!("vs"), s!("vs_5_0"))?, None, Some(&mut vertex))?;
        gpu.device.CreatePixelShader(&compile(s!("ps"), s!("ps_5_0"))?, None, Some(&mut pixel))?;
        gpu.device.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut params),
        )?;
        let params = params.unwrap();
        let context = &gpu.context;

        let started = now();
        let mut frame_times: Vec<i64> = Vec::with_capacity(seconds as usize * 1000);
        let mut previous = started;
        let mut frame = 0u32;
        while now() - started < seconds as i64 * 10_000_000 {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            if GetAsyncKeyState(VK_ESCAPE.0 as i32) < 0 {
                break;
            }
            let data = [((now() - started) as f32 / 1e7).to_bits(), steps, frame, width as u32];
            frame += 1;
            context.UpdateSubresource(&params, 0, None, data.as_ptr() as *const _, 0, 0);
            context.OMSetRenderTargets(Some(&[target.clone()]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(vertex.as_ref(), None);
            context.PSSetShader(pixel.as_ref(), None);
            context.PSSetConstantBuffers(0, Some(&[Some(params.clone())]));
            context.Draw(3, 0);
            swap_chain.Present(0, DXGI_PRESENT_ALLOW_TEARING).ok()?;
            let current = now();
            // Первые две секунды — разгон, в счёт не идут.
            if current - started > 20_000_000 {
                frame_times.push(current - previous);
            }
            previous = current;
        }
        let _ = DestroyWindow(window);

        if frame_times.is_empty() {
            println!("BENCH нет данных");
            return Ok(());
        }
        let total: i64 = frame_times.iter().sum();
        frame_times.sort_unstable();
        let slow = frame_times[frame_times.len() * 99 / 100];
        println!(
            "BENCH {width}x{height} шагов {steps}: кадров {}, средний FPS {:.1}, 1% худших не ниже {:.1} FPS",
            frame_times.len(),
            frame_times.len() as f64 * 1e7 / total as f64,
            1e7 / slow as f64
        );
        Ok(())
    }
}
